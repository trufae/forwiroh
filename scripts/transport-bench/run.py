"""Compare Iroh feature sets in isolation without unifying workspace TLS features."""
import argparse
import platform
import shutil
import subprocess
import tomllib
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--isolate-builds", action="store_true",
                    help="use separate build directories to compare first-build times")
args = parser.parse_args()
root = Path(__file__).resolve().parents[2]
work = root / "target/transport-bench"
work.mkdir(parents=True, exist_ok=True)
deps = tomllib.loads((root / "crates/forwiroh/Cargo.toml").read_text())["dependencies"]
shutil.copyfile(root / "Cargo.lock", work / "Cargo.lock")
shutil.copyfile(Path(__file__).with_name("main.rs"), work / "main.rs")
(work / "Cargo.toml").write_text(f"""
[workspace]
[package]
name = "transport-bench"
version = "0.0.0"
edition = "2024"
publish = false
[[bin]]
name = "transport-bench"
path = "main.rs"
[dependencies]
iroh = {{ version = "{deps['iroh']['version']}", default-features = false }}
noq = {{ version = "{deps['noq']['version']}", default-features = false }}
tokio = {{ version = "1", features = ["macros", "rt-multi-thread", "time"] }}
[profile.release]
opt-level = "z"
lto = "fat"
codegen-units = 1
strip = "symbols"
""")
cases = ["iroh/tls-aws-lc-rs", "iroh/tls-ring-ml-kem"]
if platform.system() == "Darwin":
    cases.append("iroh/tls-aws-lc-rs,iroh/fast-apple-datapath")
for features in cases:
    target = work / "target"
    if args.isolate_builds:
        target /= features.replace("iroh/", "")
    subprocess.run(["cargo", "build", "--release", "--target-dir", target,
                    "--features", features], cwd=work, check=True)
    binary = target / "release/transport-bench"
    if platform.system() == "Windows":
        binary = binary.with_suffix(".exe")
    print(features, binary.stat().st_size, "bytes", flush=True)
    subprocess.run([binary], check=True)
