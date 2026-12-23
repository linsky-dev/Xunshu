//! 本机验收的批量补录工具。路径从标准输入读取，使用应用现有的授权、增量连接及事务逻辑。
use std::io::{self, BufRead};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let db = PathBuf::from(args.next().ok_or_else(|| anyhow::anyhow!("缺少候选目录"))?);
    let worker = PathBuf::from(args.next().ok_or_else(|| anyhow::anyhow!("缺少正文进程"))?);
    let paths: Vec<PathBuf> = io::stdin()
        .lock()
        .lines()
        .take(65)
        .map(|line| line.map(PathBuf::from))
        .collect::<io::Result<_>>()?;
    anyhow::ensure!(
        paths.len() <= 64
            && paths.iter().all(|p| p.is_absolute()
                && p.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("pptx"))),
        "本次仅核验小批 PPTX 原件"
    );
    let options = xs_content::BuildOptions {
        strict_fail_fast: false,
        respect_battery: true,
        ..Default::default()
    };
    let stop = AtomicBool::new(false);
    let mut ingest = xs_content::DurableIngest::new(&db, &worker, &options, &stop);
    for paths in paths.chunks(4) {
        let report = ingest.upsert(paths)?;
        println!(
            "本批 {} 份，正文 {} 份，失败 {} 份",
            paths.len(),
            report.documents,
            report.failed
        );
        anyhow::ensure!(!report.cancelled, "批次取消");
    }
    Ok(())
}
