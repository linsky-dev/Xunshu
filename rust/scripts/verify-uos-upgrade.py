"""在独立的普通用户目录内测试真实跨版本升级，不写系统 dpkg 数据库。"""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def verify(before, after, work):
    root = work / "install"
    profile = work / "profile"
    docs = work / "documents"
    docs.mkdir()
    source = docs / "关于甲等同志任职的通知.txt"
    content = "决定任命顾向晴同志为测试处负责人。"
    source.write_text(content, encoding="utf-8")

    def manager(payload, *args, success=True):
        result = subprocess.run([payload / "xs-install", "--root", root, *args],
                                capture_output=True, timeout=180)
        require((result.returncode == 0) == success,
                "安装管理器退出异常 " + result.stderr.decode("utf-8", errors="replace")[-450:])

    def state():
        return json.loads((root / "active.json").read_bytes())

    def install(payload):
        manifest = payload / "release.json"
        sha = hashlib.sha256(manifest.read_bytes()).hexdigest()
        manager(payload, "install", payload, "--sha256", sha)
        active = state()["active"]
        require(active["manifest_sha256"] == sha, "活动清单指纹不一致")
        path = root / "versions" / active["directory"]
        require((path / "release.json").read_bytes() == manifest.read_bytes(), "安装清单已变化")
        version = subprocess.check_output([path / "xunshu", "--version"], timeout=20).decode().strip()
        require(version.endswith(json.loads(manifest.read_bytes())["version"]), "程序与载荷版本不一致")
        print("已安装", version, flush=True)
        return path, version

    def cli(path, *args):
        return json.loads(subprocess.check_output(
            [path / "xunshu", "--data-dir", profile, *args], timeout=90))

    def check_data(path):
        require(source.read_text(encoding="utf-8") == content, "源文档发生变化")
        for command, word, field in [("search", "任职", "results"),
                                     ("content-search", "顾向晴", "hits")]:
            matches = cli(path, command, word)[field]
            require([Path(row["path"]) for row in matches] == [source],
                    "升级后原索引未命中 " + command)

    old, v1 = install(before)
    cli(old, "init", "--root", docs)
    cli(old, "scan")
    cli(old, "content-configure", "--root", docs)
    cli(old, "content-rebuild")
    check_data(old)
    # 严格版本的旧程序不能读取新版 settings.json 的新增字段。
    # 这里模拟升级前离线备份，只操作临时合成数据，不覆盖任一用户目录。
    backup = work / "before-upgrade"
    shutil.copytree(profile, backup)
    new, v2 = install(after)
    require(v1 != v2 and new != old and state()["previous"]["directory"] == old.name,
            "需要两个不同版本，且必须保留原版本")
    # 旧格式 content.idx 与新版 SQLite 索引分开存放。记录原始状态，
    # 只启动安装包自带的监听服务，禁止测试脚本手动重建新版索引。
    print("升级后监听启动前已有新版正文库", (profile / "content_v2.db").is_file(), flush=True)
    log = work / "watch.log"
    with log.open("wb") as stream:
        watcher = subprocess.Popen([new / "xunshu", "--data-dir", profile, "watch"],
                                   stdout=stream, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + 90
            while time.monotonic() < deadline:
                require(watcher.poll() is None, "升级监听服务异常退出")
                if (profile / "content.meta.json").is_file():
                    result = cli(new, "content-search", "顾向晴")
                    if [Path(row["path"]) for row in result["hits"]] == [source]:
                        break
                time.sleep(0.5)
            else:
                raise RuntimeError("监听启动后 90 秒内正文没有恢复")
        finally:
            if watcher.poll() is None:
                watcher.send_signal(signal.SIGINT)
                watcher.wait(timeout=30)
    require(watcher.returncode == 0, "监听服务退出异常")
    print("触发启动回填", b"startup_backfill" in log.read_bytes(), flush=True)
    check_data(new)
    print("启动监听后，旧范围内的文件名和正文均可检索", flush=True)
    manager(after, "rollback")
    require(state()["active"]["directory"] == old.name, "回退失败")
    upgraded = work / "after-upgrade"
    profile.rename(upgraded)
    shutil.copytree(backup, profile)
    check_data(old)
    print("回退程序并恢复升级前的数据快照后，旧版检索通过", flush=True)
    profile.rename(work / "rollback-checked")
    upgraded.rename(profile)
    current, _ = install(after)
    check_data(current)
    settings = (profile / "settings.json").read_bytes()
    manager(after, "uninstall")
    require(state()["active"] is None and not list((root / "versions").glob("release-*")),
            "卸载后有残余版本")
    require((profile / "settings.json").read_bytes() == settings, "卸载修改用户设置")
    check_data(after)
    print("卸载后版本目录已清空，合成文档、设置及两种索引均已保留", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", required=True, type=Path)
    parser.add_argument("--after", required=True, type=Path)
    parser.add_argument("--temp-root", required=True, type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir=str(args.temp_root.resolve()), prefix="xs-upgrade-") as tmp:
        verify(args.before.resolve(), args.after.resolve(), Path(tmp))
