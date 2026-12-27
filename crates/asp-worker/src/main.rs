//! Fiscenvo-ASP: the background workers (sending, reports to the tax authorities, MyInvois, MLS, webhooks, SML and national SMPs) and,
//! under leader election, the periodic tasks: one service of a scaled deployment (docs/DEPLOYMENT.md). Configuration from the
//! environment (docs/CONFIGURATION.md); SIGTERM drains it.

#[tokio::main]
async fn main() {
    fiscenvo_asp::main_for(fiscenvo_asp::config::Service::Worker).await;
}
