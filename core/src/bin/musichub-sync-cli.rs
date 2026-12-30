use musichub_sync_core::cli::{request, Command};
use std::process::ExitCode;

const HELP: &str = "musichub-sync-cli <command>
  status           Status und Projekt-IDs / Status and project IDs
  sync             Abgleich anfordern / Request a sync
  pause | resume   Pausieren oder fortsetzen / Pause or resume
  include <id>     Projekt abgleichen / Sync project
  exclude <id>     Projekt auslassen / Skip project

Benötigt die laufende App. / Requires the running app.";

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let command = match args.as_slice() {
        [] | ["-h" | "--help" | "help"] => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        ["status"] => Command::Status,
        ["sync"] => Command::Sync,
        ["pause"] => Command::Pause,
        ["resume"] => Command::Resume,
        [action @ ("include" | "exclude"), id] if !id.is_empty() => Command::Project {
            id: id.to_string(),
            sync: *action == "include",
        },
        _ => {
            eprintln!("{HELP}");
            return ExitCode::from(2);
        }
    };
    match request(command) {
        Ok(Ok(reply)) => {
            println!("{reply}");
            return ExitCode::SUCCESS;
        }
        Ok(Err(message)) => eprintln!("{message}"),
        Err(e) => eprintln!("Music Hub Sync antwortet nicht / No reply from Music Hub Sync: {e}"),
    }
    ExitCode::FAILURE
}
