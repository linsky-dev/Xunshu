"""检查解包后程序的搜索和图形兼容路径。现代 Windows 运行器不能替代 Win7 实机。"""
from pathlib import Path
import argparse
import json
import os
import subprocess
import tempfile
import zipfile


def verify(app, work, win7):
    profile = work / "data"
    docs = work / "documents"
    docs.mkdir()
    text = docs / "关于甲等同志任职的通知.txt"
    text.write_text("决定任命林知衡同志负责档案工作。", encoding="utf-8")
    with zipfile.ZipFile(docs / "年度资料.zip", "w") as archive:
        archive.writestr("附件/预算表.csv", "事项,责任人\n归档,陈远\n".encode())
    if win7 and (app / "resources/onnxruntime.dll").exists():
        raise RuntimeError("Win7 包包含不兼容的模型运行库")

    def cli(*args):
        return json.loads(subprocess.check_output(
            [app / "xunshu.exe", "--data-dir", profile, *args], timeout=90))

    cli("init", "--root", docs)
    cli("scan")
    cli("content-configure", "--root", docs)
    cli("content-rebuild")
    for command, query, expected in [("search", "任职", text),
                                     ("content-search", "林知衡", text),
                                     ("content-search", "陈远", docs / "年度资料.zip")]:
        hits = cli(command, query)["hits" if command == "content-search" else "results"]
        if [Path(row["path"]) for row in hits] != [expected]:
            raise RuntimeError("检索失败 " + query)
        print("通过", command, query)
    for mode in ("normal", "fallback"):
        env = dict(os.environ)
        if mode == "fallback":
            # 在子进程内模拟系统 OpenGL 装载失败，不修改系统和用户环境。
            env["GLUTIN_WGL_OPENGL_DLL"] = str(work / "missing-gl.dll")
        result = subprocess.run([app / "xs-ui.exe", "--standalone", "--data-dir", profile,
                                 "--content", "--smoke-test", "--query", "林知衡"],
                                capture_output=True, timeout=45, env=env)
        if result.returncode or b"XS_UI_CONTENT_SMOKE_OK cjk_font=true" not in result.stderr:
            raise RuntimeError((mode, result.returncode, result.stderr[-500:]))
        print("通过", mode, "中文字体、正文进程与命中预览")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", type=Path)
    parser.add_argument("--win7", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir=Path.cwd(), prefix="xs-native-") as directory:
        verify(args.app.resolve(), Path(directory), args.win7)
