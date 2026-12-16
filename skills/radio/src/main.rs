use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    xa_skill_radio::run().await
}
