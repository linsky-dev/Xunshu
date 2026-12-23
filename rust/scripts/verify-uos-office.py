"""用合成办公样本复验从 DEB 解出的程序，不访问用户索引或联网。"""
import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import zipfile


def make_doc(path, person):
    with zipfile.ZipFile(path, "w") as doc:
        doc.writestr("[Content_Types].xml",
                     '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
                     '<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>')
        doc.writestr("word/document.xml",
                     '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
                     '<w:body><w:p><w:r><w:t>决定任命' + person +
                     '同志为测试处负责人。</w:t></w:r></w:p></w:body></w:document>')


def verify(app, work, legacy_settings=False):
    docs = work / "合成文档"
    docs.mkdir()
    make_doc(docs / "关于甲等同志任职的通知.docx", "林知衡")
    make_doc(work / "汇总材料.docx", "宋云岚")
    with zipfile.ZipFile(docs / "年度汇编.zip", "w") as archive:
        archive.write(work / "汇总材料.docx", "组织/汇总材料.docx")
    (docs / "预算台账.csv").write_text("类别,金额\n溪桥专项,2026\n", encoding="utf-8")
    (docs / "工作情况.txt").write_text("原生正文验收。霁月办公。", encoding="utf-8")
    (docs / "对照代码.py").write_text('print("青麓排除")', encoding="utf-8")
    pdf = "2027管综数学-公式练习册.pdf"
    shutil.copyfile(app / "self-test/scanned.pdf", docs / pdf)

    def cli(*args):
        return json.loads(subprocess.check_output(
            [app / "xunshu", "--data-dir", work / "profile", *args], timeout=120))

    cli("init", "--root", docs)
    cli("scan")
    cli("content-configure", "--ocr", "--root", docs)
    report = cli("content-rebuild")
    if not report["complete"] or report["failed"] or report["documents"] != 5:
        raise RuntimeError(report)
    if legacy_settings:
        # 复现旧版布尔字段。此后只允许查询，不能靠重新建库掩盖范围变化。
        settings = work / "profile/settings.json"
        old = json.loads(settings.read_bytes())
        old.pop("content_mode", None)
        old["content_follows_roots"] = True
        original = json.dumps(old, ensure_ascii=False, indent=2).encode()
        settings.write_bytes(original)
        status = cli("status")
        if status.get("ok") is False or "error" in status:
            raise RuntimeError(status)
    cases = [
        ("search", "2027管综", pdf),
        ("search", "对照代码", "对照代码.py"),
        ("content-search", "林知衡", "关于甲等同志任职的通知.docx"),
        ("content-search", "宋云岚", "年度汇编.zip"),
        ("content-search", "溪桥专项", "预算台账.csv"),
        ("content-search", "霁月办公", "工作情况.txt"),
        ("content-search", "本地文件", pdf),
        ("content-search", "青麓排除", None),
    ]
    for mode, query, expected in cases:
        hits = cli(mode, query)["results" if mode == "search" else "hits"]
        paths = [Path(item["path"]) for item in hits]
        if paths != ([docs / expected] if expected else []):
            raise RuntimeError((mode, query, paths))
        print("通过", mode, query, expected or "无正文命中")
    if legacy_settings:
        if settings.read_bytes() != original:
            raise RuntimeError("只读查询意外改写旧设置")
        print("旧版 content_follows_roots 加载通过，原配置字节不变，原索引命中通过")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", type=Path)
    parser.add_argument("--temp-root", type=Path, required=True)
    parser.add_argument("--legacy-settings", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir=str(args.temp_root.resolve()), prefix="xs-office-") as root:
        verify(args.app.resolve(), Path(root), args.legacy_settings)
