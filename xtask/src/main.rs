//! `cargo xtask <command>` — Track B build orchestration.
//!
//! Commands:
//!   check       fmt --check, clippy -D warnings, build — for every crate, on its
//!               own correct target (xtask: host; toolchain-smoketest/boot: UEFI;
//!               kernel: x86_64-unknown-none)
//!   deny        cargo-deny license/advisory check
//!   qemu        build `boot` + `kernel`, boot the real loader->kernel pipeline
//!               under QEMU+OVMF headless, translate the kernel's debug-exit code
//!               into this process's exit code
//!   gdb         same boot, but paused with a gdbstub on :1234 for `target remote`
//!   smoketest   the original M0 check: build + boot *only* toolchain-smoketest
//!               (kept working on its own, unchanged, alongside the M1 pipeline
//!               above — see its own crate doc for why it still exists)
//!   selftest    M2: build `kernel` with `--features exception-selftest` and boot
//!               it the same way `qemu` does, so the deliberate exception matrix
//!               (see kernel/src/selftest.rs) actually runs under QEMU — the
//!               normal `qemu` path above is unaffected and keeps exercising the
//!               feature-off success path
//!
//! No external arg-parsing crate: six subcommands don't justify the dependency.

use std::path::{Path, PathBuf};
use std::process::{exit, Command};

const SMOKETEST_BIN: &str = "toolchain-smoketest";
const BOOT_BIN: &str = "boot";
const KERNEL_BIN: &str = "kernel";
const UEFI_TARGET: &str = "x86_64-unknown-uefi";
const KERNEL_TARGET: &str = "x86_64-unknown-none";
// Ubuntu 26.04's `ovmf` package ships the 4M-flash variants under these exact names —
// verified by `find /usr/share -iname '*OVMF*'` during M0 setup; the un-suffixed
// OVMF_CODE.fd/OVMF_VARS.fd names assumed earlier don't exist on this distro.
const OVMF_CODE: &str = "/usr/share/OVMF/OVMF_CODE_4M.fd";
const OVMF_VARS: &str = "/usr/share/OVMF/OVMF_VARS_4M.fd";

// QEMU's isa-debug-exit device turns a guest write of `v` into a process exit
// code of `(v << 1) | 1`. These are the values each binary's own `qemu_exit`
// call uses — kept in one place here too so xtask's interpretation of a given
// raw exit code can name which binary produced it.
const KERNEL_EXIT_SUCCESS: u32 = 0x20;
const KERNEL_EXIT_FAILURE: u32 = 0x21;
const LOADER_EXIT_FAILURE: u32 = 0x22;
// M2: kernel exited due to an unhandled CPU exception (see kernel/src/idt.rs)
// — distinct from KERNEL_EXIT_FAILURE so this alone says which happened.
const KERNEL_EXIT_EXCEPTION: u32 = 0x23;
const SMOKETEST_EXIT_SUCCESS: u32 = 0x10;

fn main() {
    let cmd = std::env::args().nth(1).unwrap_or_default();
    let code = match cmd.as_str() {
        "check" => run_check(),
        "deny" => cargo(&["deny", "check"]),
        "qemu" => run_qemu(false),
        "gdb" => run_qemu(true),
        "smoketest" => run_smoketest(),
        "selftest" => run_selftest(),
        other => {
            eprintln!(
                "unknown xtask command: '{other}'\nusage: cargo xtask <check|deny|qemu|gdb|smoketest|selftest>"
            );
            2
        }
    };
    exit(code);
}

fn run_check() -> i32 {
    // Each crate builds for its own correct target: xtask is a host CLI tool,
    // toolchain-smoketest/boot are UEFI applications, kernel is a freestanding
    // x86_64-unknown-none binary — none of them can build for another's target.
    for step in [
        &["fmt", "--all", "--check"][..],
        &[
            "clippy",
            "--package",
            "xtask",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ][..],
        &[
            "clippy",
            "--package",
            SMOKETEST_BIN,
            "--target",
            UEFI_TARGET,
            "--",
            "-D",
            "warnings",
        ][..],
        &["build", "--package", SMOKETEST_BIN, "--target", UEFI_TARGET][..],
        &[
            "clippy",
            "--package",
            BOOT_BIN,
            "--target",
            UEFI_TARGET,
            "--",
            "-D",
            "warnings",
        ][..],
        &["build", "--package", BOOT_BIN, "--target", UEFI_TARGET][..],
        &[
            "clippy",
            "--package",
            KERNEL_BIN,
            "--target",
            KERNEL_TARGET,
            "--",
            "-D",
            "warnings",
        ][..],
        &["build", "--package", KERNEL_BIN, "--target", KERNEL_TARGET][..],
    ] {
        let c = cargo(step);
        if c != 0 {
            return c;
        }
    }
    0
}

fn cargo(args: &[&str]) -> i32 {
    eprintln!("+ cargo {}", args.join(" "));
    Command::new("cargo")
        .args(args)
        .status()
        .unwrap_or_else(|e| panic!("failed to spawn cargo {args:?}: {e}"))
        .code()
        .unwrap_or(1)
}

/// Build `boot` (UEFI target) and `kernel` (x86_64-unknown-none target), boot
/// them together under QEMU+OVMF as `boot` loads and jumps to `kernel`, and
/// decode the debug-exit code against the three binaries that could have
/// produced it (loader failure, kernel success, kernel failure).
fn run_qemu(wait_for_debugger: bool) -> i32 {
    for step in [
        &["build", "--package", BOOT_BIN, "--target", UEFI_TARGET][..],
        &["build", "--package", KERNEL_BIN, "--target", KERNEL_TARGET][..],
    ] {
        let c = cargo(step);
        if c != 0 {
            return c;
        }
    }

    let repo_root = workspace_root();
    let boot_efi = repo_root.join(format!("target/{UEFI_TARGET}/debug/{BOOT_BIN}.efi"));
    let kernel_elf = repo_root.join(format!("target/{KERNEL_TARGET}/debug/{KERNEL_BIN}"));
    let esp_img = repo_root.join("target/esp-m1.img");

    if let Err(e) = build_esp_image(&boot_efi, Some(&kernel_elf), &esp_img) {
        eprintln!("failed to build ESP image: {e}");
        return 1;
    }

    let raw = match boot_qemu(&esp_img, wait_for_debugger, &boot_efi) {
        Ok(raw) => raw,
        Err(code) => return code,
    };

    match decode_exit(raw) {
        Some(KERNEL_EXIT_SUCCESS) => {
            eprintln!("kernel signaled success (0x{KERNEL_EXIT_SUCCESS:x})");
            0
        }
        Some(KERNEL_EXIT_FAILURE) => {
            eprintln!("kernel signaled failure (0x{KERNEL_EXIT_FAILURE:x}) — reached kernel_main, but it failed its own checks");
            1
        }
        Some(KERNEL_EXIT_EXCEPTION) => {
            eprintln!("kernel signaled an unhandled CPU exception (0x{KERNEL_EXIT_EXCEPTION:x}) — see the EXCEPTION diagnostic in the serial log above");
            1
        }
        Some(LOADER_EXIT_FAILURE) => {
            eprintln!("boot loader signaled failure (0x{LOADER_EXIT_FAILURE:x}) — never reached the kernel; see the serial log above");
            1
        }
        Some(other) => {
            eprintln!("unrecognized debug-exit code (0x{other:x})");
            1
        }
        None => {
            eprintln!(
                "QEMU exited without a debug-exit signal (raw status {raw}) — crash or host issue"
            );
            1
        }
    }
}

/// M2: build `kernel` with `--features exception-selftest` and boot it the
/// same way `run_qemu` does, so `kernel/src/selftest.rs`'s deliberate
/// exception matrix actually runs under QEMU+OVMF. Its own dispatcher path
/// reuses the normal success/failure codes (0x20 all cases passed, 0x21 one
/// or more mismatched) rather than the production exception path's 0x23 —
/// see that module's doc comment for why that is unambiguous in practice.
fn run_selftest() -> i32 {
    for step in [
        &["build", "--package", BOOT_BIN, "--target", UEFI_TARGET][..],
        &[
            "build",
            "--package",
            KERNEL_BIN,
            "--target",
            KERNEL_TARGET,
            "--features",
            "exception-selftest",
        ][..],
    ] {
        let c = cargo(step);
        if c != 0 {
            return c;
        }
    }

    let repo_root = workspace_root();
    let boot_efi = repo_root.join(format!("target/{UEFI_TARGET}/debug/{BOOT_BIN}.efi"));
    let kernel_elf = repo_root.join(format!("target/{KERNEL_TARGET}/debug/{KERNEL_BIN}"));
    let esp_img = repo_root.join("target/esp-selftest.img");

    if let Err(e) = build_esp_image(&boot_efi, Some(&kernel_elf), &esp_img) {
        eprintln!("failed to build ESP image: {e}");
        return 1;
    }

    let raw = match boot_qemu(&esp_img, false, &boot_efi) {
        Ok(raw) => raw,
        Err(code) => return code,
    };

    match decode_exit(raw) {
        Some(KERNEL_EXIT_SUCCESS) => {
            eprintln!("exception self-test matrix: all cases passed (0x{KERNEL_EXIT_SUCCESS:x})");
            0
        }
        Some(KERNEL_EXIT_FAILURE) => {
            eprintln!("exception self-test matrix: one or more cases failed (0x{KERNEL_EXIT_FAILURE:x}) — see the per-case PASS/FAIL lines in the serial log above");
            1
        }
        Some(KERNEL_EXIT_EXCEPTION) => {
            eprintln!("exception self-test matrix: an unhandled exception escaped the test harness (0x{KERNEL_EXIT_EXCEPTION:x}) — see the serial log above");
            1
        }
        Some(LOADER_EXIT_FAILURE) => {
            eprintln!("boot loader signaled failure (0x{LOADER_EXIT_FAILURE:x}) — never reached the kernel; see the serial log above");
            1
        }
        Some(other) => {
            eprintln!("unrecognized debug-exit code (0x{other:x})");
            1
        }
        None => {
            eprintln!(
                "QEMU exited without a debug-exit signal (raw status {raw}) — crash or host issue"
            );
            1
        }
    }
}

/// The original M0 check, kept working unchanged alongside the M1 pipeline
/// above: build + boot *only* `toolchain-smoketest`, on its own single-file ESP.
fn run_smoketest() -> i32 {
    let build = cargo(&["build", "--package", SMOKETEST_BIN, "--target", UEFI_TARGET]);
    if build != 0 {
        return build;
    }

    let repo_root = workspace_root();
    let efi_bin = repo_root.join(format!("target/{UEFI_TARGET}/debug/{SMOKETEST_BIN}.efi"));
    let esp_img = repo_root.join("target/esp-smoketest.img");

    if let Err(e) = build_esp_image(&efi_bin, None, &esp_img) {
        eprintln!("failed to build ESP image: {e}");
        return 1;
    }

    let raw = match boot_qemu(&esp_img, false, &efi_bin) {
        Ok(raw) => raw,
        Err(code) => return code,
    };

    match decode_exit(raw) {
        Some(SMOKETEST_EXIT_SUCCESS) => {
            eprintln!("smoketest signaled success (0x{SMOKETEST_EXIT_SUCCESS:x})");
            0
        }
        Some(other) => {
            eprintln!("smoketest signaled failure (0x{other:x})");
            1
        }
        None => {
            eprintln!(
                "QEMU exited without a debug-exit signal (raw status {raw}) — crash or host issue"
            );
            1
        }
    }
}

fn decode_exit(raw: i32) -> Option<u32> {
    if raw >= 0 && raw % 2 == 1 {
        Some((raw >> 1) as u32)
    } else {
        None
    }
}

fn boot_qemu(
    esp_img: &Path,
    wait_for_debugger: bool,
    efi_bin_for_gdb_hint: &Path,
) -> Result<i32, i32> {
    if !Path::new(OVMF_CODE).exists() || !Path::new(OVMF_VARS).exists() {
        eprintln!(
            "OVMF firmware not found at {OVMF_CODE} / {OVMF_VARS} — install the `ovmf` package \
             (see tools/scripts/setup-dev-env.sh)."
        );
        return Err(1);
    }

    let mut args = vec![
        "-machine".into(),
        "q35".into(),
        "-m".into(),
        "256M".into(),
        "-drive".into(),
        format!("if=pflash,format=raw,readonly=on,file={OVMF_CODE}"),
        "-drive".into(),
        format!("if=pflash,format=raw,readonly=on,file={OVMF_VARS}"),
        "-drive".into(),
        format!("format=raw,file={}", esp_img.display()),
        "-device".into(),
        "isa-debug-exit,iobase=0xf4,iosize=0x04".into(),
        "-serial".into(),
        "stdio".into(),
        "-display".into(),
        "none".into(),
        "-no-reboot".into(),
    ];

    if wait_for_debugger {
        args.push("-s".into());
        args.push("-S".into());
        eprintln!(
            "QEMU paused, waiting for a debugger. In another terminal:\n  \
             gdb {}\n  (gdb) target remote :1234\n  (gdb) continue",
            efi_bin_for_gdb_hint.display()
        );
    }

    eprintln!("+ qemu-system-x86_64 {}", args.join(" "));
    let status = Command::new("qemu-system-x86_64")
        .args(&args)
        .status()
        .unwrap_or_else(|e| panic!("failed to spawn qemu-system-x86_64: {e}"));
    Ok(status.code().unwrap_or(-1))
}

/// Build a minimal FAT ESP image via mtools (no loop-mount, no root required):
/// always `EFI/BOOT/BOOTX64.EFI` (the loader, or the smoke test when there's no
/// separate kernel), and `EFI/BOOT/KERNEL.ELF` too when `kernel_elf` is given.
fn build_esp_image(
    boot_efi: &Path,
    kernel_elf: Option<&Path>,
    esp_img: &Path,
) -> std::io::Result<()> {
    if !boot_efi.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("expected EFI binary at {}", boot_efi.display()),
        ));
    }
    if let Some(k) = kernel_elf {
        if !k.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("expected kernel ELF at {}", k.display()),
            ));
        }
    }
    if let Some(parent) = esp_img.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if esp_img.exists() {
        std::fs::remove_file(esp_img)?;
    }

    run_tool(
        "dd",
        &[
            "if=/dev/zero",
            &format!("of={}", esp_img.display()),
            "bs=1M",
            "count=64",
        ],
    )?;
    run_tool("mformat", &["-i", &path_str(esp_img), "::"])?;
    run_tool("mmd", &["-i", &path_str(esp_img), "::/EFI"])?;
    run_tool("mmd", &["-i", &path_str(esp_img), "::/EFI/BOOT"])?;
    run_tool(
        "mcopy",
        &[
            "-i",
            &path_str(esp_img),
            &path_str(boot_efi),
            "::/EFI/BOOT/BOOTX64.EFI",
        ],
    )?;
    if let Some(k) = kernel_elf {
        run_tool(
            "mcopy",
            &[
                "-i",
                &path_str(esp_img),
                &path_str(k),
                "::/EFI/BOOT/KERNEL.ELF",
            ],
        )?;
    }
    Ok(())
}

fn run_tool(tool: &str, args: &[&str]) -> std::io::Result<()> {
    eprintln!("+ {tool} {}", args.join(" "));
    let status = Command::new(tool).args(args).status()?;
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "{tool} exited with {status}"
        )));
    }
    Ok(())
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn workspace_root() -> PathBuf {
    // xtask's own manifest dir is <root>/xtask; the workspace root is its parent.
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask crate must live directly under the workspace root")
        .to_path_buf()
}
