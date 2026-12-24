pub mod server;

use crate::client::UnixClient;

pub async fn run(client: &UnixClient) -> Result<(), server::McpError> {
    server::run_stdio(client).await
}
