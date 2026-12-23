"""仅在一次性构建目录调整 Win7 的剪贴板与系统绑定。保留原始 crate 和许可。"""
from pathlib import Path
import hashlib
import tarfile
import tomllib

lock = Path("Cargo.lock")
raw = lock.read_text(encoding="utf-8")
package = next(p for p in tomllib.loads(raw)["package"] if p["name"] == "arboard")
archive = Path("arboard-3.7.0.crate")
if package["version"] != "3.7.0" or hashlib.sha256(archive.read_bytes()).hexdigest() != package["checksum"]:
    raise SystemExit("剪贴板组件版本或摘要不一致")
with tarfile.open(archive) as source:
    source.extractall("target/win7-vendor", filter="data")
base = Path("target/win7-vendor/arboard-3.7.0")
path = base / "src/platform/windows.rs"
code = path.read_text(encoding="utf-8")
start = code.index("let hr = unsafe { PathCchStripPrefix(")
end = code.index("\n\t\t\twide\n", start)
# 文件管理器剪贴板只需移除盘符路径或 UNC 的扩展前缀，设备路径保持原值。
code = code[:start] + r'''if wide.starts_with(&[92, 92, 63, 92]) {
                if wide[4..].starts_with(&[85, 78, 67, 92]) {
                    wide.drain(0..6);
                    wide[0] = 92;
                } else if wide.len() >= 8 && wide[5] == 58 && wide[6] == 92 {
                    wide.drain(0..4);
                }
            }''' + code[end:]
code = code.replace("PathCchStripPrefix, ", "").replace(", S_OK}", "}")
if "PathCchStripPrefix" in code:
    raise SystemExit("仍引用 Win8 路径接口")
path.write_text(code, encoding="utf-8")
# 仅将这一条从 registry 切换为等版本路径源。其他依赖保持锁定，构建仍使用 --locked。
old = ('name = "arboard"\nversion = "3.7.0"\nsource = "' + package["source"]
       + '"\nchecksum = "' + package["checksum"] + '"')
if raw.count(old) != 1:
    raise SystemExit("锁文件不匹配")
lock.write_text(raw.replace(old, 'name = "arboard"\nversion = "3.7.0"'), encoding="utf-8")
with Path("Cargo.toml").open("a", encoding="utf-8") as manifest:
    manifest.write('\n[patch.crates-io.arboard]\npath = "target/win7-vendor/arboard-3.7.0"\n')

# GNU 链接器会优先选取 windows-sys 的 raw-dylib 导入库。
# 对 Win7 的依赖副本直接指定微软文档中的 Ole32 实现，避免加载 Win8 的 combase。
raw = lock.read_text(encoding="utf-8")
package = next(p for p in tomllib.loads(raw)["package"]
               if p["name"] == "windows-sys" and p["version"] == "0.61.2")
archive = Path("windows-sys-0.61.2.crate")
if hashlib.sha256(archive.read_bytes()).hexdigest() != package["checksum"]:
    raise SystemExit("系统绑定摘要不一致")
with tarfile.open(archive) as source:
    source.extractall("target/win7-vendor", filter="data")
path = Path("target/win7-vendor/windows-sys-0.61.2/src/Windows/Win32/System/Com/mod.rs")
code = path.read_text(encoding="utf-8")
symbol = '"combase.dll" "system" fn CoTaskMemFree('
if code.count(symbol) != 1:
    raise SystemExit("系统内存释放接口发生变化")
path.write_text(code.replace(symbol, symbol.replace('combase.dll', 'ole32.dll')), encoding="utf-8")
old = ('name = "windows-sys"\nversion = "0.61.2"\nsource = "' + package["source"]
       + '"\nchecksum = "' + package["checksum"] + '"')
if raw.count(old) != 1:
    raise SystemExit("系统绑定锁文件不匹配")
lock.write_text(raw.replace(old, 'name = "windows-sys"\nversion = "0.61.2"'), encoding="utf-8")
with Path("Cargo.toml").open("a", encoding="utf-8") as manifest:
    manifest.write('\n[patch.crates-io.windows-sys]\npath = "target/win7-vendor/windows-sys-0.61.2"\n')
