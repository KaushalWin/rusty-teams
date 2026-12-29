use clap::Subcommand;
use serde_json::{Value, json};

use crate::client::Client;
use crate::failure::Failure;
use crate::output::{Format, Printer, moment, text_of};

#[derive(Debug, Subcommand)]
pub enum EventVerb {
    /// Prints each event as it comes, until you stop it.
    ///
    /// Each event has a cursor (with --output jsonl) to go on from later. An event events_missing
    /// says that some are gone, because the app was restarted or too much happened: list the
    /// messages since your last event, then go on from its cursor.
    Watch {
        /// Only these. Without one, all allowed ones.
        #[arg(value_name = "CONVERSATION")]
        conversations: Vec<String>,
        /// Only this kind, such as new_message or reaction_changed. Can be there several times.
        #[arg(long = "type", value_name = "TYPE")]
        types: Vec<String>,
        /// Everything after the event with this cursor. Without it, only what happens from now on.
        #[arg(long, value_name = "CURSOR")]
        since: Option<String>,
        /// Ends after the first event, or the first few that come together.
        #[arg(long)]
        once: bool,
        /// With --once: ends only when nothing more came for this long.
        #[arg(long, value_name = "SECONDS", requires = "once", default_value_t = 0,
              value_parser = clap::value_parser!(u64).range(0..=50))]
        quiet: u64,
    },
}

pub async fn event(verb: EventVerb, format: Format, printer: &mut Printer) -> Result<(), Failure> {
    let EventVerb::Watch {
        conversations,
        types,
        since,
        once,
        quiet,
    } = verb;
    if format == Format::Json && !once {
        return Err(Failure::argument(
            "event watch never ends, so it has no json. Use --output jsonl or --once",
        ));
    }
    let client = Client::new()?;
    let mut since = json!(since);
    let mut came = false;
    loop {
        let timeout = match (since.is_null(), came) {
            // The first answer comes at once and says from where on.
            (true, _) => Some(0),
            (false, true) => Some(quiet),
            (false, false) => None,
        };
        let asked = json!({
            "since": since,
            "conversations": conversations,
            "types": types,
            "timeout_seconds": timeout,
        });
        let mut answer = match client.ask("event", "wait", &asked).await {
            // Broken off while it waited. Asking again loses nothing and tells whether the app is
            // closed.
            Err(failure) if failure.code == "internal" => {
                client.ask("event", "wait", &asked).await?
            }
            answer => answer?,
        };
        since = answer["since"].take();
        let items = match answer["items"].take() {
            Value::Array(items) => items,
            _ => Vec::new(),
        };
        let nothing = items.is_empty();
        printer.items(items, line)?;
        came |= !nothing;
        if once && came && (nothing || quiet == 0) {
            if format == Format::Json {
                printer.end(since.as_str().map(str::to_owned))?;
            }
            return Ok(());
        }
    }
}

fn line(item: &Value) -> String {
    let who = match item["sender"].as_str() {
        Some(_) => format!("{}: ", text_of(item, "sender")),
        None => String::new(),
    };
    let what = ["preview", "outcome", "join_url", "state"]
        .into_iter()
        .map(|field| text_of(item, field))
        .find(|text| !text.is_empty())
        .unwrap_or_default();
    format!(
        "{}  {}  {who}{what}  {}",
        moment(item, "time"),
        text_of(item, "type"),
        text_of(item, "conversation_id"),
    )
}
