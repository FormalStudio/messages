use anyhow::Result;
use messages_mcp::server::MessagesMcp;
use rmcp::ServiceExt;
use rmcp::service::ServerInitializeError;

#[tokio::main]
async fn main() -> Result<()> {
    let service = match MessagesMcp::from_config().serve(rmcp::transport::stdio()).await {
        // A client that only looks at what the server is starts no session before it leaves.
        Err(ServerInitializeError::ConnectionClosed(_)) => return Ok(()),
        started => started?,
    };
    service.waiting().await?;
    Ok(())
}
