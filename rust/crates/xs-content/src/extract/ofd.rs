//! GB/T 33190-2016 的 OFD 文档清单、页面顺序与正文提取。

use super::{check_archive, decode, entity, member, Location, Segments, MAX_EXPANDED, MAX_TEXT};
use anyhow::{ensure, Context, Result};
use quick_xml::{events::Event, Reader, XmlVersion};

const MAX_PAGES: u32 = 4096;

/// 只解析归档内的位置。绝对包路径以 / 开头，其他位置相对于声明它的 XML。
pub(super) fn container_path(base: &str, location: &str) -> Result<String> {
    let location = location.trim();
    ensure!(
        !location.is_empty() && location.len() <= 1024 && !location.contains(['\\', ':', '\0']),
        "OFD 归档位置无效"
    );
    let (mut components, location) = if let Some(rooted) = location.strip_prefix('/') {
        (Vec::new(), rooted)
    } else {
        let base = base.rsplit_once('/').map_or("", |(dir, _)| dir);
        (
            base.split('/')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>(),
            location,
        )
    };
    for part in location.split('/') {
        match part {
            "." => (),
            ".." => ensure!(components.pop().is_some(), "OFD 位置越出归档根目录"),
            "" => anyhow::bail!("OFD 归档位置含空路径段"),
            part => components.push(part),
        }
    }
    ensure!(!components.is_empty(), "OFD 归档位置缺少文件名");
    Ok(components.join("/"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Manifest,
    Document,
    Page,
}

fn fields(bytes: &[u8], part: Part) -> Result<Vec<String>> {
    let source = decode(bytes)?;
    let mut reader = Reader::from_str(&source);
    let mut parents = Vec::<Vec<u8>>::new();
    let mut results = Vec::new();
    let mut text = String::new();
    let mut root_seen = false;
    let mut text_depth = None;
    let mut total = 0;
    let expected_root: &[u8] = match part {
        Part::Manifest => b"OFD",
        Part::Document => b"Document",
        Part::Page => b"Page",
    };
    loop {
        let event = reader.read_event()?;
        match event {
            Event::Start(ref tag) | Event::Empty(ref tag) => {
                let local = tag.local_name();
                let name = local.as_ref();
                let empty = matches!(event, Event::Empty(_));
                if parents.is_empty() {
                    ensure!(!root_seen && name == expected_root, "OFD XML 根元素无效");
                    root_seen = true;
                }
                let parent = parents.last().map(Vec::as_slice);
                if part == Part::Document
                    && name == b"Page"
                    && parent == Some(b"Pages")
                    && parents.len() == 2
                {
                    let location = tag
                        .try_get_attribute("BaseLoc")?
                        .context("OFD 页面缺少 BaseLoc")?
                        .decoded_and_normalized_value(
                            quick_xml::XmlVersion::Implicit1_0,
                            reader.decoder(),
                        )?;
                    ensure!(results.len() < MAX_PAGES as usize, "OFD 页数超出预算");
                    results.push(location.into_owned());
                }
                if !empty {
                    ensure!(parents.len() < 128, "OFD XML 嵌套过深");
                    if (part == Part::Manifest
                        && name == b"DocRoot"
                        && parent == Some(b"DocBody")
                        && parents.len() == 2)
                        || (part == Part::Page
                            && name == b"TextCode"
                            && parent == Some(b"TextObject"))
                    {
                        text_depth = Some(parents.len() + 1);
                    }
                    parents.push(name.to_vec());
                }
            }
            Event::End(_) => {
                if text_depth == Some(parents.len()) {
                    total += text.len();
                    ensure!(
                        total <= MAX_TEXT && results.len() < 8192,
                        "OFD 正文或目录超出抽取预算"
                    );
                    results.push(std::mem::take(&mut text));
                    text_depth = None;
                }
                parents.pop().context("OFD XML 结束标签缺少开始标签")?;
            }
            Event::Text(data) if text_depth.is_some() => {
                text.push_str(&data.xml_content(XmlVersion::Implicit1_0)?)
            }
            Event::CData(data) if text_depth.is_some() => {
                text.push_str(&data.xml_content(XmlVersion::Implicit1_0)?)
            }
            Event::GeneralRef(reference) if text_depth.is_some() => text.push(entity(&reference)?),
            Event::DocType(_) => anyhow::bail!("OFD 不允许 DTD 或外部实体"),
            Event::Eof => break,
            _ => (),
        }
        ensure!(text.len() <= MAX_TEXT, "OFD 正文超出抽取预算");
    }
    ensure!(root_seen && parents.is_empty(), "OFD XML 不完整");
    Ok(results)
}

pub(super) fn extract(bytes: &[u8], result: &mut Segments) -> Result<()> {
    let mut archive = check_archive(bytes)?;
    let mut budget = MAX_EXPANDED;
    let manifest = member(&mut archive, "OFD.xml", &mut budget)?;
    let roots = fields(&manifest, Part::Manifest)?;
    ensure!(!roots.is_empty(), "OFD 缺少文档入口");
    let mut number = 0;
    for root in roots {
        let document_path = container_path("OFD.xml", &root)?;
        let document = member(&mut archive, &document_path, &mut budget)?;
        for location in fields(&document, Part::Document)? {
            number += 1;
            ensure!(number <= MAX_PAGES, "OFD 页数超出预算");
            let page_path = container_path(&document_path, &location)?;
            let page = member(&mut archive, &page_path, &mut budget)?;
            let content = fields(&page, Part::Page)?.join("\n");
            result.add(&content, Location::Page { number })?;
        }
    }
    ensure!(number > 0, "OFD 未找到页面");
    Ok(())
}
