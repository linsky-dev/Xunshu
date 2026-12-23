"""准备 R29 送签材料，在目标统信系统上核对回签包。不会执行包内程序。"""
import argparse
import hashlib
from pathlib import Path
import subprocess
import sys
import tempfile
import zipfile


RUST = Path(__file__).resolve().parents[1]
ORIGINAL = {
    "amd64": "f51ee51ee48b994daf15f3b9dbcde20c3e5a7d4cc1976f31957e78d357f3d9d6",
    "arm64": "653c10062eb74d324847a1c866f0d6b70f8c3cbe006c297bfbc7aa80da92e0ee",
}


def digest(stream):
    sha = hashlib.sha256()
    for chunk in iter(lambda: stream.read(1024 * 1024), b""):
        sha.update(chunk)
    return sha.hexdigest()


def file_hash(path):
    with path.open("rb") as stream:
        return digest(stream)


def require(ok, message):
    if not ok:
        raise ValueError(message)


def prepare(packages, output):
    files = {}
    letter = RUST / "docs/UOS_SIGNING_R29.md"
    body = letter.read_text(encoding="utf-8")
    for arch, expected in ORIGINAL.items():
        path = packages / ("Xunshu-UOS-0.20.0-rc.1-R29-" + arch + ".deb")
        require(file_hash(path) == expected, "发布摘要不符 " + path.name)
        require(any(all(field in line for field in (path.name, expected, str(path.stat().st_size)))
                    for line in body.splitlines()), "申请函与原件不符 " + path.name)
        files[path.name] = expected
    files[letter.name] = file_hash(letter)
    sums = "".join(h + "  " + name + "\n" for name, h in files.items()).encode()
    require(output.suffix.lower() == ".zip", "输出应为 ZIP 文件")
    # 同盘生成并逐项复读，通过后才替换送签包。仅允许清单中列出的四项。
    with tempfile.TemporaryDirectory(dir=str(output.parent)) as tmp:
        staged = Path(tmp) / output.name
        with zipfile.ZipFile(staged, "w", compression=zipfile.ZIP_STORED) as archive:
            for name in files:
                archive.write(letter if name == letter.name else packages / name, name)
            archive.writestr("SHA256SUMS", sums)
        with zipfile.ZipFile(staged) as archive:
            require(archive.namelist() == list(files) + ["SHA256SUMS"], "附件清单异常")
            require(archive.read("SHA256SUMS") == sums, "校验清单异常")
            for name, expected in files.items():
                with archive.open(name) as stream:
                    require(digest(stream) == expected, "归档内容不符 " + name)
        staged.replace(output)
    print("送签包已复核", output, file_hash(output))


def tar_hash(path, flag):
    # 比较解压后的完整 tar 流，包含权限、属主、维护脚本及文件内容。
    with subprocess.Popen(["/usr/bin/dpkg-deb", flag, str(path)], stdout=subprocess.PIPE) as proc:
        result = digest(proc.stdout)
        require(proc.wait() == 0, "读取 DEB 失败 " + path.name)
    return result


def compare(original, signed, arch):
    for path in (original, signed):
        for field, value in (("Package", "xunshu-test"), ("Version", "0.20.0~rc.1-29"),
                             ("Architecture", arch)):
            actual = subprocess.check_output(
                ["/usr/bin/dpkg-deb", "-f", str(path), field], timeout=30)
            require(actual.decode().strip() == value, "包字段不匹配 " + field)
    for flag in ("--ctrl-tarfile", "--fsys-tarfile"):
        require(tar_hash(original, flag) == tar_hash(signed, flag),
                "回签包内容发生变化，暂停发布并向签名方核实 " + flag)


def verify(original, signed, returned_sha):
    fingerprint = file_hash(original)
    arch = next((k for k, v in ORIGINAL.items() if v == fingerprint), None)
    require(arch, "原件不属于 R29 送签清单")
    require(file_hash(signed) == returned_sha.lower(), "回签文件与受理渠道提供的摘要不符")
    result = subprocess.run(["/usr/bin/deepin-deb-verify", "-f", str(signed)], timeout=120)
    require(result.returncode == 0, "统信验签失败，不能发布")
    require(fingerprint != returned_sha.lower(), "回签文件仍是未签名原件")
    compare(original, signed, arch)
    require(file_hash(signed) == returned_sha.lower() and file_hash(original) == fingerprint,
            "核验期间文件发生变化")
    print(arch, "验签和内容比对通过，仍需在默认策略下实测安装、升级与卸载")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    bundle = commands.add_parser("prepare", help="仅打包 R29 两份原件、申请函与校验清单")
    bundle.add_argument("--packages", type=Path, default=RUST.parent / "dist/installer")
    bundle.add_argument("--output", type=Path,
                        default=RUST.parent / "dist/Xunshu-UOS-R29-signing-request.zip")
    check = commands.add_parser("verify", help="在统信上核对回签包")
    check.add_argument("--original", type=Path, required=True)
    check.add_argument("--signed", type=Path, required=True)
    check.add_argument("--sha256", required=True, help="受理渠道提供的回签文件 SHA-256")
    args = parser.parse_args()
    if args.action == "prepare":
        prepare(args.packages.resolve(), args.output.absolute())
    else:
        verify(args.original.resolve(), args.signed.resolve(), args.sha256)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.SubprocessError, zipfile.BadZipFile) as error:
        sys.exit(str(error))
