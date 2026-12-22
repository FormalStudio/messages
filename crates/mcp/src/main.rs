use anyhow::Result;
use messages_mcp::server::MessagesMcp;
use rmcp::ServiceExt;

#[tokio::main]
async fn main() -> Result<()> {
    let service = MessagesMcp::from_config().serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}
