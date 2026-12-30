use musichub_sync_core::cli::{request, Command, SongAction, SongCommand};
use std::process::ExitCode;

const HELP: &str = "musichub-sync-cli <command>
  status           Status und Projekt-IDs / Status and project IDs
  sync             Abgleich anfordern / Request a sync
  pause | resume   Pausieren oder fortsetzen / Pause or resume
  include <id>     Projekt abgleichen / Sync project
  exclude <id>     Projekt auslassen / Skip project

  songs            Projekte, Tracks und Verknüpfungen / Projects, tracks and links
  preview <projectId> <trackId> <absolute-folder>
  link    <projectId> <trackId> <absolute-folder> --confirm <previewId>
  approve <projectId> <trackId> <absolute-folder> --keep-local <previewId>

Erster Link beendet den Vollabgleich. Downloads und Konfliktkopien sind möglich.
Nach dem Abgleich erneut preview aufrufen. approve lässt offene Dateien lokal
und aktiviert automatische Uploads für künftige Änderungen in Stems/ und Versionen/.
First link stops mirror sync. Downloads and conflict copies are possible.
Run preview again after sync. approve keeps pending files local and enables
automatic uploads for future changes in Stems/ and Versionen/.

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
        ["songs"] => Command::Songs(SongCommand::List),
        [verb, project, track, folder, rest @ ..]
            if !project.is_empty() && !track.is_empty() && std::path::Path::new(folder).is_absolute() =>
        {
            let action = match (*verb, rest) {
                ("preview", []) => SongAction::Preview,
                ("link", ["--confirm", id]) if !id.is_empty() => SongAction::Link(id.to_string()),
                ("approve", ["--keep-local", id]) if !id.is_empty() => SongAction::ApproveLocal(id.to_string()),
                _ => {
                    eprintln!("{HELP}");
                    return ExitCode::from(2);
                }
            };
            Command::Songs(SongCommand::Folder {
                project_id: project.to_string(), track_id: track.to_string(), folder: folder.into(), action,
            })
        }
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
