"""用本次编译的程序及已固定摘要的离线资源生成统信候选包。"""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
PROGRAMS = ("xunshu", "xs-ui", "xs-content-worker", "xs-model-worker", "xs-install")
# v0.18.0-alpha.11 仅提供离线模型、推理库、字体及合成自检样本。
BASE = {
    "amd64": "2c35bc658d8c05ff3d7cf8eb5d3dffad23ed97907bc6649132f11b415d89055f",
    "arm64": "a8c8a83caff4334488423286487086fc08806243ab86b7ffee5bc020033131e1",
}


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def write(path, data):
    path.parent.mkdir(exist_ok=True, parents=True)
    path.write_text(data, encoding="utf-8")


def package(args, stage):
    arch = args.arch
    if sha(args.base) != BASE[arch]:
        raise ValueError("资源包的版本或架构错误，拒绝解包")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    if version != "0.20.0-rc.1":
        raise ValueError("请先核对候选修订号及 Debian 升级顺序")
    output = args.out / f"Xunshu-UOS-{version}-R29-{arch}.deb"
    args.out.mkdir(exist_ok=True, parents=True)
    if output.exists():
        raise FileExistsError(output)
    base = stage / "base"
    subprocess.run(["dpkg-deb", "-x", args.base, base], check=True)
    tree = stage / "package"
    app = tree / "opt/xunshu-test"
    share = tree / "usr/share"
    docs = share / "doc/xunshu-test"
    for part in ("resources", "self-test"):
        shutil.copytree(base / "opt/xunshu-test" / part, app / part)
    resources = app / "resources"
    for name, record in json.loads((resources / "inference.json").read_text())["files"].items():
        if sha(resources / name) != record["sha256"]:
            raise ValueError(f"资源摘要不符 {name}")
    for name in PROGRAMS:
        shutil.copyfile(args.bins / name, app / name)
    # 与 xs-install 的载荷契约一致，安装管理器不安装自身。
    files = {p.relative_to(app).as_posix(): {"bytes": p.stat().st_size, "sha256": sha(p)}
             for p in sorted(app.rglob("*")) if p.is_file() and p != app / "xs-install"}
    write(app / "release.json", json.dumps(dict(schema=1, platform="linux", version=version,
                                               files=files), indent=2) + "\n")
    audit = subprocess.run(["python3", ROOT / "scripts/audit-linux-abi.py", "--architecture",
                            arch, "--max-glibc", "2.28", *PROGRAMS, "resources/libonnxruntime.so"],
                           cwd=app, stdout=subprocess.PIPE, text=True)
    if audit.returncode:
        raise ValueError(audit.stdout)
    write(docs / "linux-abi.json", audit.stdout)
    shutil.copytree(args.notices, docs / "licenses")
    shutil.copyfile(ROOT / "LICENSE", docs / "copyright")
    shutil.copyfile(ROOT / "vendor/glutin-winit/LICENSE", docs / "glutin-winit.LICENSE")
    shutil.copyfile(ROOT / "THIRD_PARTY.md", docs / "THIRD_PARTY.md")
    for src, dst in (("xunshu-test.desktop", "applications"),
                     ("com.xunshu.Xunshu.Test.metainfo.xml", "metainfo"),
                     ("xunshu.png", "icons/hicolor/256x256/apps")):
        folder = share / dst
        folder.mkdir(parents=True)
        shutil.copyfile(ROOT / "assets" / src, folder / ("xunshu-test.png" if src.endswith(".png") else src))
    size = sum(p.stat().st_size for p in tree.rglob("*") if p.is_file())
    deps = ("libc6 (>= 2.28), libgcc-s1 | libgcc1, libstdc++6, libx11-6, libx11-xcb1, "
            "libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0, libwayland-client0, "
            "libegl1, libfontconfig1" + (", libgl1" if arch == "amd64" else ""))
    write(tree / "DEBIAN/control", f"""Package: xunshu-test
Version: 0.20.0~rc.1-29
Architecture: {arch}
Section: utils
Priority: optional
Maintainer: Xunshu contributors
Homepage: https://github.com/linsky-dev/Xunshu
Installed-Size: {(size + 1023) // 1024}
Depends: {deps}
Description: Xunshu offline desktop search (R29 candidate)
 Local file name and office document search with optional offline OCR.
""")
    for path in [tree, *tree.rglob("*")]:
        path.chmod(0o755 if path.is_dir() or (path.parent == app and path.name in PROGRAMS) else 0o644)
    candidate = stage / output.name
    subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, candidate], check=True)
    with candidate.open("rb") as src, output.open("xb") as dst:
        shutil.copyfileobj(src, dst)
    if sha(output) != sha(candidate):
        raise OSError("安装包写入校验失败")
    print(sha(output), output.name)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--arch", choices=BASE, required=True)
    for key in ("base", "bins", "notices", "out"):
        parser.add_argument("--" + key, type=Path, required=True)
    with tempfile.TemporaryDirectory(prefix="xunshu-deb-") as tmp:
        package(parser.parse_args(), Path(tmp))
