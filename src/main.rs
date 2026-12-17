#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tisser::cli::run().await
}
