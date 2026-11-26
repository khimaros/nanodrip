//! pre-compresses `src/index.html` and computes its etag at build time so the
//! device serves it gzipped with zero runtime cpu or heap cost.

use std::env;
use std::path::PathBuf;
use std::process::Command;

const SOURCE: &str = "src/index.html";
const SCRIPT: &str = r#"
import gzip, hashlib, pathlib, sys
raw = pathlib.Path(sys.argv[1]).read_bytes()
out = pathlib.Path(sys.argv[2])
(out / "index.html.gz").write_bytes(gzip.compress(raw, compresslevel=9, mtime=0))
(out / "index.etag").write_text('"' + hashlib.sha256(raw).hexdigest()[:16] + '"')
"#;

fn main() {
    println!("cargo:rerun-if-changed={SOURCE}");
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let status = Command::new("python3")
        .args(["-c", SCRIPT, SOURCE])
        .arg(&out)
        .status()
        .expect("run python3 to compress index.html");
    assert!(status.success(), "compressing {SOURCE} failed");
}
