"""用旧 DEB 建库，验证 R31 加载早期 v1 配置时的窗口、检索及保存行为。"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def verify(before, after, work):
    docs = work / "文件夹"
    docs.mkdir()
    source = docs / "关于甲等同志任职的通知.txt"
    source.write_text("决定任命林知衡同志负责档案工作。", encoding="utf-8")
    profile = work / "配置"
    settings = profile / "settings.json"

    def cli(app, *args):
        return json.loads(subprocess.check_output(
            [app / "xunshu", "--data-dir", profile, *args], timeout=45))

    def reject(app, reason):
        result = subprocess.run([app / "xunshu", "--data-dir", profile, "status"],
                                capture_output=True, timeout=30)
        require(result.returncode != 0 and reason.encode() in result.stderr,
                "未按预期拒绝配置 " + reason)

    cli(before, "init", "--root", docs)
    cli(before, "scan")
    cli(before, "content-configure", "--root", docs)
    cli(before, "content-rebuild")
    baseline = cli(before, "status")
    old = json.loads(settings.read_bytes())
    old.pop("content_mode", None)
    old["content_follows_roots"] = True
    original = json.dumps(old, ensure_ascii=False, indent=2).encode()
    settings.write_bytes(original)
    reject(before, "unknown field `content_follows_roots`")
    print("R29 复现旧配置加载失败")

    for enabled, follow, current, expected in [
        (True, False, None, "independent"),
        (False, True, None, "disabled"),
        (False, False, None, "disabled"),
        (True, True, "independent", "independent"),
        (True, False, "follow_name", "follow_name"),
        (True, True, None, "follow_name"),
    ]:
        raw = dict(old, content_enabled=enabled, content_follows_roots=follow)
        if current:
            raw["content_mode"] = current
        data = json.dumps(raw, ensure_ascii=False, indent=2).encode()
        settings.write_bytes(data)
        status = cli(after, "status")
        normalized = dict(raw, content_mode=expected)
        del normalized["content_follows_roots"]
        require(status["settings"] == normalized, "迁移改变设置 " + expected)
        require(status["index"]["scope_matches"] and
                status["index"]["generation"] == baseline["index"]["generation"],
                "文件名索引范围或代次改变")
        require(settings.read_bytes() == data, "只读状态查询改写了配置")
    print("新旧字段组合 6 项通过，原目录、目录身份与文件名索引代次不变")

    for command, word, key in [("search", "任职", "results"),
                               ("content-search", "林知衡", "hits")]:
        require([Path(h["path"]) for h in cli(after, command, word)[key]] == [source],
                "未直接命中旧索引 " + command)
    require(settings.read_bytes() == original, "检索改写了旧设置")
    env = dict(os.environ, LIBGL_ALWAYS_SOFTWARE="1")
    for key in ("WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS"):
        env.pop(key, None)
    ui = subprocess.run(["xvfb-run", "-a", "-e", "/dev/stderr", "-s", "-screen 0 1280x800x24",
                         after / "xs-ui", "--data-dir", profile, "--content",
                         "--smoke-test", "--query", "林知衡"],
                        env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=45)
    require(ui.returncode == 0 and b"XS_UI_CONTENT_SMOKE_OK cjk_font=true" in ui.stdout,
            f"旧配置窗口验收失败，退出码 {ui.returncode} " + ui.stdout.decode(errors="replace")[-800:])
    print("旧配置直启原生窗口、中文字体、正文命中与预览通过")

    settings.write_bytes(original)
    cli(after, "content-enable-ocr")
    saved = json.loads(settings.read_bytes())
    require("content_follows_roots" not in saved and saved["content_mode"] == "follow_name"
            and saved["ocr_enabled"], "保存未转换为新字段")
    require(cli(after, "status")["settings"] == saved, "保存后重启读取失败")
    print("主动保存后只写新字段，重启读取通过")

    settings.write_bytes(original.replace(b'"content_follows_roots": true',
                                          b'"content_follows_roots": true, "extra_key": 1'))
    reject(after, "unknown field `extra_key`")
    settings.write_bytes(original.replace(b'"content_follows_roots": true',
                                          b'"content_follows_roots": true, "content_follows_roots": false'))
    reject(after, "duplicate field")
    print("无关未知字段及重复字段仍被拒绝")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True, help="解包的 R29 应用目录")
    parser.add_argument("--after", type=Path, required=True, help="解包的新版应用目录")
    parser.add_argument("--temp-root", type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir=str(args.temp_root.resolve()), prefix="xs-settings-") as root:
        verify(args.before.resolve(), args.after.resolve(), Path(root))
