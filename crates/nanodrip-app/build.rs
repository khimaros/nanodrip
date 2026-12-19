//! compiles `nanodrip-analytics` + `nanodrip-wasm` to wasm32, embeds the
//! module into `src/index.html`, pre-compresses the result, and computes its
//! etag at build time so the device serves it gzipped with zero runtime cost.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

const SOURCE: &str = "src/index.html";
const ANALYTICS_SRC: &str = "../nanodrip-analytics/src/lib.rs";
const WASM_SRC: &str = "../nanodrip-wasm/src/lib.rs";
const SCRIPT: &str = r#"
import base64, gzip, hashlib, pathlib, sys
html = pathlib.Path(sys.argv[1]).read_text("utf-8")
wasm = pathlib.Path(sys.argv[2]).read_bytes()
out = pathlib.Path(sys.argv[3])
rendered = html.replace("__ANALYTICS_WASM__", base64.b64encode(wasm).decode("ascii"))
raw = rendered.encode("utf-8")
(out / "index.html").write_bytes(raw)
(out / "index.html.gz").write_bytes(gzip.compress(raw, compresslevel=9, mtime=0))
(out / "index.etag").write_text('"' + hashlib.sha256(raw).hexdigest()[:16] + '"')
"#;

fn host_rustc() -> Command {
    let mut cmd = Command::new("rustc");
    // keep the caller's pinned toolchain (e.g. mise's RUSTUP_TOOLCHAIN=1.99.0),
    // switching away only when building firmware under the esp fork toolchain.
    if env::var("RUSTUP_TOOLCHAIN").as_deref() == Ok("esp") {
        match env::var("HOST_RUSTUP_TOOLCHAIN") {
            Ok(toolchain) if !toolchain.is_empty() => {
                cmd.env("RUSTUP_TOOLCHAIN", toolchain);
            }
            _ => {
                cmd.env_remove("RUSTUP_TOOLCHAIN");
            }
        }
    }
    cmd.env_remove("RUSTFLAGS");
    cmd.env_remove("CARGO_ENCODED_RUSTFLAGS");
    cmd
}

fn build_wasm(out: &Path) -> PathBuf {
    let rlib = out.join("libnanodrip_analytics.rlib");
    let wasm = out.join("nanodrip_wasm.wasm");
    let status = host_rustc()
        .args([
            "--edition",
            "2021",
            "--crate-type",
            "rlib",
            "--crate-name",
            "nanodrip_analytics",
            "--target",
            "wasm32-unknown-unknown",
            "-C",
            "opt-level=z",
            "-C",
            "panic=abort",
            ANALYTICS_SRC,
            "-o",
        ])
        .arg(&rlib)
        .status()
        .expect("run rustc for nanodrip_analytics wasm32");
    assert!(
        status.success(),
        "compiling {ANALYTICS_SRC} for wasm32 failed"
    );

    let status = host_rustc()
        .args([
            "--edition",
            "2021",
            "--crate-type",
            "cdylib",
            "--crate-name",
            "nanodrip_wasm",
            "--target",
            "wasm32-unknown-unknown",
            "-C",
            "opt-level=z",
            "-C",
            "lto=yes",
            "-C",
            "panic=abort",
            "-C",
            "strip=symbols",
            "--extern",
        ])
        .arg(format!("nanodrip_analytics={}", rlib.display()))
        .args([WASM_SRC, "-o"])
        .arg(&wasm)
        .status()
        .expect("run rustc for nanodrip_wasm wasm32");
    assert!(status.success(), "compiling {WASM_SRC} for wasm32 failed");
    wasm
}

fn main() {
    println!("cargo:rerun-if-changed={SOURCE}");
    println!("cargo:rerun-if-changed={ANALYTICS_SRC}");
    println!("cargo:rerun-if-changed={WASM_SRC}");
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let wasm = build_wasm(&out);
    let status = Command::new("python3")
        .args(["-c", SCRIPT, SOURCE])
        .arg(&wasm)
        .arg(&out)
        .status()
        .expect("run python3 to embed wasm and compress index.html");
    assert!(status.success(), "rendering {SOURCE} failed");
}
