use super::*;
use crate::tools::tests::test_ctx as ctx;
use std::io::Write;
use tempfile::NamedTempFile;

fn write_tmp(content: &str) -> NamedTempFile {
    let mut f = NamedTempFile::new().unwrap();
    f.write_all(content.as_bytes()).unwrap();
    f
}

#[tokio::test]
async fn read_returns_line_numbered_content() {
    let f = write_tmp("alpha\nbeta\ngamma\n");
    let out = ReadTool
        .invoke(json!({"file_path": f.path().to_str().unwrap()}), &ctx())
        .await
        .unwrap();
    assert!(out.ok);
    assert!(out.content.contains("1\talpha"), "got: {}", out.content);
    assert!(out.content.contains("2\tbeta"));
    assert!(out.content.contains("3\tgamma"));
}

#[tokio::test]
async fn read_with_offset_limit() {
    let f = write_tmp("a\nb\nc\nd\ne\n");
    let out = ReadTool
        .invoke(
            json!({"file_path": f.path().to_str().unwrap(), "offset": 2, "limit": 2}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(out.ok);
    assert!(out.content.contains("2\tb"));
    assert!(out.content.contains("3\tc"));
    assert!(!out.content.contains("1\ta"));
    assert!(!out.content.contains("4\td"));
}

#[tokio::test]
async fn read_with_a_huge_offset_or_limit() {
    let f = write_tmp("a\nb\nc");
    for (offset, expected) in [(2, "     2\tb\n     3\tc\n"), (u64::MAX, "")] {
        let path = f.path().to_str().unwrap();
        let args = json!({"file_path": path, "offset": offset, "limit": u64::MAX});
        let out = ReadTool.invoke(args, &ctx()).await.unwrap();
        assert_eq!((out.ok, out.content.as_str()), (true, expected));
    }
}

#[tokio::test]
async fn read_binary_file_errors() {
    let mut f = NamedTempFile::new().unwrap();
    f.write_all(&[0xff, 0xfe, 0x00, 0x01]).unwrap();
    let out = ReadTool
        .invoke(json!({"file_path": f.path().to_str().unwrap()}), &ctx())
        .await
        .unwrap();
    assert!(!out.ok);
    assert!(out.content.contains("non-UTF-8"));
}
