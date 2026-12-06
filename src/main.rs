mod agents;
mod apiprov;
mod brief;
mod cms;
mod cron;
mod error;
mod materials;
mod mcp;
mod photo_review;
mod photos;
mod program_audit;
mod program_photos;
mod program_reply;
mod program_submission;
mod scenarios;
mod sources;
mod store;
mod web;

#[tokio::main]
async fn main() {
    // `progulki mcp` — встроенный MCP-сервер, его запускает агент Прогула по stdio.
    if std::env::args().nth(1).as_deref() == Some("mcp") {
        if let Err(error) = mcp::serve_stdio().await {
            eprintln!("MCP-сервер «Прогулок» остановился: {}", error.1);
            std::process::exit(1);
        }
        return;
    }
    if let Err(error) = web::serve().await {
        eprintln!("Приложение не запустилось: {}", error.1);
        std::process::exit(1);
    }
}
