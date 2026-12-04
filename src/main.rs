mod agents;
mod apiprov;
mod brief;
mod cms;
mod cron;
mod error;
mod materials;
mod photo_review;
mod photos;
mod program_photos;
mod program_reply;
mod program_submission;
mod scenarios;
mod sources;
mod store;
mod web;

#[tokio::main]
async fn main() {
    if let Err(error) = web::serve().await {
        eprintln!("Приложение не запустилось: {}", error.1);
        std::process::exit(1);
    }
}
