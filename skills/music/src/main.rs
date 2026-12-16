#[tokio::main]
async fn main() -> anyhow::Result<()> {
    xa_skill_music::run().await
}
