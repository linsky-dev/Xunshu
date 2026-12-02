//! 政务版式和压缩包合成样本。

use serde_json::Value;
use std::{
    io::{Cursor, Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
};

fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn extract(ext: &str, bytes: &[u8]) -> Value {
    extract_with_limit(ext, bytes, "20")
}

fn extract_with_limit(ext: &str, bytes: &[u8], limit: &str) -> Value {
    let worker = std::env::var_os("XS_CONTENT_TEST_WORKER_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_xs-content-worker")));
    let mut process = Command::new(worker)
        .arg(ext)
        .env("XUNSHU_ARCHIVE_CONTENT_MIB", limit)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    process.stdin.take().unwrap().write_all(bytes).unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn ofd(first_location: &str) -> Vec<u8> {
    let manifest = br#"<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016"><ofd:DocBody><ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot></ofd:DocBody></ofd:OFD>"#;
    let document = format!(
        r#"<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016"><ofd:Pages><ofd:Page ID="7" BaseLoc="{first_location}"/><ofd:Page ID="3" BaseLoc="/Doc_0/Pages/first.xml"/></ofd:Pages></ofd:Document>"#
    );
    let page = |s: &str| {
        format!(
            r#"<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016"><ofd:Content><ofd:Layer><ofd:TextObject><ofd:TextCode>{s}</ofd:TextCode></ofd:TextObject></ofd:Layer></ofd:Content></ofd:Page>"#
        )
    };
    zip(&[
        ("OFD.xml", manifest),
        ("Doc_0/Document.xml", document.as_bytes()),
        (
            "Doc_0/Pages/second.xml",
            page("国发〔2026〕12号 &amp; 附件").as_bytes(),
        ),
        ("Doc_0/Pages/first.xml", page("合成版式第二页").as_bytes()),
    ])
}

#[test]
fn ofd_follows_document_page_order_and_rejects_paths_above_archive_root() {
    let response = extract("ofd", &ofd("Pages/second.xml"));
    assert_eq!(response["status"], "complete", "{response}");
    assert_eq!(response["segments"][0]["text"], "国发〔2026〕12号 & 附件");
    assert_eq!(response["segments"][0]["location"]["number"], 1);
    assert_eq!(response["segments"][1]["text"], "合成版式第二页");
    assert_eq!(response["segments"][1]["location"]["number"], 2);
    assert_eq!(extract("ofd", &ofd("../../outside.xml"))["status"], "error");
}

#[test]
fn nested_zip_indexes_member_names_and_body_locations_without_writing_them() {
    let inner = zip(&[("公文.ofd", &ofd("Pages/second.xml"))]);
    let outer = zip(&[
        ("附件/资料.zip", &inner),
        ("空目录/说明.txt", "待办清单".as_bytes()),
    ]);
    let response = extract("zip", &outer);
    assert_eq!(response["status"], "complete", "{response}");
    let items = response["segments"].as_array().unwrap();
    assert!(items
        .iter()
        .any(|item| item["text"] == "附件/资料.zip!/公文.ofd"));
    let hit = items
        .iter()
        .find(|item| item["text"] == "合成版式第二页")
        .unwrap();
    assert_eq!(hit["location"]["member"], "附件/资料.zip!/公文.ofd");
    assert_eq!(hit["location"]["inner"]["number"], 2);
    let unsafe_zip = zip(&[("../跳出.txt", b"ignored")]);
    assert_eq!(extract("zip", &unsafe_zip)["status"], "error");
    let limited = extract_with_limit("zip", &outer, "0");
    let items = limited["segments"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["text"], "附件/资料.zip");
    assert_eq!(items[1]["text"], "空目录/说明.txt");
}

#[test]
fn flat_tar_indexes_members_without_extracting_symlinks() {
    let mut tar = tar::Builder::new(Vec::new());
    let text = "归档正文";
    let mut header = tar::Header::new_ustar();
    header.set_size(text.len() as u64);
    header.set_mode(0o600);
    header.set_cksum();
    tar.append_data(&mut header, "archive/note.txt", text.as_bytes())
        .unwrap();
    let mut link = tar::Header::new_ustar();
    link.set_size(0);
    link.set_entry_type(tar::EntryType::Symlink);
    link.set_mode(0o600);
    tar.append_link(&mut link, "archive/link.txt", "../outside.txt")
        .unwrap();
    let response = extract("tar", &tar.into_inner().unwrap());
    assert_eq!(response["status"], "complete", "{response}");
    assert_eq!(response["segments"][0]["text"], "archive/note.txt");
    assert_eq!(response["segments"][1]["text"], "归档正文");
    assert_eq!(response["segments"][1]["location"]["inner"]["line"], 1);
    assert_eq!(response["segments"].as_array().unwrap().len(), 2);
}

#[test]
fn sevenz_reads_synthetic_member_name_and_text() {
    // 由 7-Zip 构造的合成归档，未携带宿主路径与时间戳。
    let bytes = [
        0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c, 0x00, 0x04, 0xf7, 0x4c, 0x85, 0xed, 0x23, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x4e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xcf, 0x97,
        0x60, 0x65, 0x01, 0x00, 0x1e, 0x53, 0x79, 0x6e, 0x74, 0x68, 0x65, 0x74, 0x69, 0x63, 0x20,
        0x61, 0x72, 0x63, 0x68, 0x69, 0x76, 0x65, 0x64, 0x20, 0x6d, 0x65, 0x65, 0x74, 0x69, 0x6e,
        0x67, 0x20, 0x74, 0x65, 0x78, 0x74, 0x00, 0x01, 0x04, 0x06, 0x00, 0x01, 0x09, 0x23, 0x00,
        0x07, 0x0b, 0x01, 0x00, 0x01, 0x21, 0x21, 0x01, 0x00, 0x0c, 0x1f, 0x00, 0x08, 0x0a, 0x01,
        0xc5, 0xe5, 0x10, 0x90, 0x00, 0x00, 0x05, 0x01, 0x19, 0x0c, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x11, 0x13, 0x00, 0x6e, 0x00, 0x6f, 0x00, 0x74,
        0x00, 0x65, 0x00, 0x2e, 0x00, 0x74, 0x00, 0x78, 0x00, 0x74, 0x00, 0x00, 0x00, 0x19, 0x00,
        0x15, 0x06, 0x01, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    let response = extract("7z", &bytes);
    assert_eq!(response["status"], "complete", "{response}");
    assert_eq!(response["segments"][0]["text"], "note.txt");
    assert_eq!(
        response["segments"][1]["text"],
        "Synthetic archived meeting text"
    );
}

#[test]
fn wps_compatibility_validates_container_instead_of_guessing_from_suffix() {
    let wps = zip(&[(
        "word/document.xml",
        br#"<w:document xmlns:w="urn:test"><w:body><w:p><w:r><w:t>Synthetic WPS</w:t></w:r></w:p></w:body></w:document>"#,
    )]);
    assert_eq!(extract("wps", &wps)["segments"][0]["text"], "Synthetic WPS");
    assert_eq!(
        extract("doc", b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1invalid")["status"],
        "error"
    );
    assert_eq!(extract("ppt", b"unknown-input")["status"], "error");
    assert_eq!(extract("xls", b"unknown-input")["status"], "error");
}

#[test]
fn binary_office_and_wps_compatible_variants_preserve_document_locations() {
    let mut samples =
        zip::ZipArchive::new(Cursor::new(include_bytes!("fixtures/legacy-synthetic.zip"))).unwrap();
    for (name, extensions, text, key, location) in [
        (
            "notice.doc",
            ["doc", "wps"],
            "寻枢合成公文正文",
            "number",
            serde_json::json!(1),
        ),
        (
            "budget.xls",
            ["xls", "et"],
            "寻枢合成预算单元格",
            "address",
            serde_json::json!("B3"),
        ),
        (
            "slides.ppt",
            ["ppt", "dps"],
            "寻枢合成第二页",
            "number",
            serde_json::json!(2),
        ),
    ] {
        let mut source = Vec::new();
        samples
            .by_name(name)
            .unwrap()
            .read_to_end(&mut source)
            .unwrap();
        for ext in extensions {
            let response = extract(ext, &source);
            assert_eq!(response["status"], "complete", "{ext} {response}");
            let hits = response["segments"].as_array().unwrap();
            assert!(
                hits.iter()
                    .any(|hit| hit["text"] == text && hit["location"][key] == location),
                "{ext} {response}"
            );
        }
    }
}
