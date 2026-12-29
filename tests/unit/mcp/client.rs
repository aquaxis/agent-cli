use super::*;

#[tokio::test]
async fn a_line_that_is_not_utf8_does_not_end_the_connection() {
    let script = r#"printf 'log \377\n'
            read -r initialize; echo '{"jsonrpc":"2.0","id":1,"result":{}}'
            read -r initialized; read -r list
            printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"t","description":"\377"}]}}\n'
            read -r end"#;
    let server = McpServerConfig {
        name: "s".into(),
        command: "sh".into(),
        args: vec!["-c".into(), script.into()],
        ..Default::default()
    };
    let (_client, tools) = McpClient::connect(&server, 5_000).await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "t");
}
