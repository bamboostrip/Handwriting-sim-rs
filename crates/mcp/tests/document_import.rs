//! 文档底图导入的真实链路测试（LibreOffice/Word 转 PDF + pdfium 栅格化 + 区域识别）。
//!
//! 依赖缺失时按明确的环境错误**跳过**（不是静默吞错）：
//! - 没有 Microsoft Word / LibreOffice → 跳过；
//! - 二进制里没有可用的 pdfium → 跳过。
//!
//! 有依赖时必须成功，其它任何错误都算测试失败。

use std::path::Path;

use handwrite_sim_api::agent::{self, FilePolicy};

#[test]
fn docx_document_import_end_to_end() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/omml-sample.docx");
    let dir = tempfile::tempdir().unwrap();
    let policy = FilePolicy::new(
        vec![fixture.parent().unwrap().to_path_buf()],
        vec![dir.path().to_path_buf()],
        false,
    )
    .unwrap();

    let out = match agent::import_document(
        &policy,
        fixture.to_str().unwrap(),
        dir.path().to_str().unwrap(),
        true,
    ) {
        Ok(out) => out,
        Err(err) if err.contains("Microsoft Word 或 LibreOffice") => {
            eprintln!("跳过：本机没有 Word/LibreOffice（{err}）");
            return;
        }
        Err(err) if err.contains("pdfium") => {
            eprintln!("跳过：pdfium 不可用（{err}）");
            return;
        }
        Err(err) => panic!("文档导入失败：{err}"),
    };

    assert!(!out.pages.is_empty(), "应至少生成一页底图");
    for page in &out.pages {
        assert!(Path::new(page).is_file(), "页面文件不存在：{page}");
    }
    // 样张里有 Word 公式：底图导入只统计数量（含表格/空公式），不转换、保持印刷体。
    assert!(out.omml_count > 0, "应统计到 OMML 公式");
}
