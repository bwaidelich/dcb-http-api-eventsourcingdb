mod mapping;
mod store;

use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use dcb_http_gateway::{ServerOptions, Software};
use url::Url;

use store::{Connection, EventSourcingDb};

/// Offers the DCB HTTP API in front of EventSourcingDB.
#[derive(Parser)]
#[command(version)]
struct Options {
    /// Where EventSourcingDB listens
    #[arg(long, env = "DCB_HTTP_EVENTSOURCINGDB_URL", default_value = "http://127.0.0.1:3000")]
    eventsourcingdb: Url,

    /// API token of EventSourcingDB
    #[arg(long, env = "DCB_HTTP_EVENTSOURCINGDB_TOKEN", hide_env_values = true)]
    eventsourcingdb_token: String,

    /// Subject of the events, without those below it
    #[arg(long, env = "DCB_HTTP_EVENTSOURCINGDB_SUBJECT", default_value = "/", value_parser = mapping::subject)]
    eventsourcingdb_subject: String,

    /// What EventSourcingDB's event types start with, followed by a dot and the type in the API
    #[arg(
        long,
        env = "DCB_HTTP_EVENTSOURCINGDB_TYPE_PREFIX",
        default_value = "dcb.runtime",
        value_parser = mapping::type_prefix
    )]
    eventsourcingdb_type_prefix: String,

    /// Seconds to wait for an answer of EventSourcingDB
    #[arg(long, env = "DCB_HTTP_EVENTSOURCINGDB_TIMEOUT", default_value_t = 10)]
    eventsourcingdb_timeout: u64,

    #[command(flatten)]
    server: ServerOptions,
}

#[tokio::main]
async fn main() -> ExitCode {
    let options = Options::parse();
    let connection = Connection {
        url: options.eventsourcingdb,
        token: options.eventsourcingdb_token,
        subject: options.eventsourcingdb_subject,
        type_prefix: options.eventsourcingdb_type_prefix,
        timeout: Duration::from_secs(options.eventsourcingdb_timeout.max(1)),
    };
    let gateway = Software { name: env!("CARGO_PKG_NAME"), version: env!("CARGO_PKG_VERSION") };
    dcb_http_gateway::run(gateway, options.server, EventSourcingDb::connect(connection)).await
}
