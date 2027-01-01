use anyhow::{Result, anyhow, bail};
use kanade_ipc::{Manage, StoreProblem, StoreState, manage::Action};
use std::num::NonZeroU64;
mod dictionary;
mod projects;
/// Windows opens a console for this program when it is started from the Start
/// menu or Explorer, unless the packaged manifest tells Windows 11 24H2 or
/// later not to. Releasing a console that no other process uses closes it; a
/// shell that started the program keeps its own.
#[cfg(all(feature = "native", windows))]
fn release_own_console() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleProcessList(processes: *mut u32, count: u32) -> u32;
        fn FreeConsole() -> i32;
    }
    let mut processes = [0u32; 2];
    unsafe {
        if GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) == 1 {
            FreeConsole();
        }
    }
}
fn main() -> Result<()> {
    #[cfg(windows)]
    kanade_ipc::windows::leave_no_crash_record();
    std::panic::set_hook(Box::new(|info| {
        kanade_ui::failures::panicked(info);
        eprintln!("kanade-ui: interface failure");
    }));
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("assist") | Some("assist-json") => {
            use std::io::Read;
            let mut text = String::new();
            std::io::stdin()
                .take(64 * 1024 + 1)
                .read_to_string(&mut text)?;
            let findings =
                kanade_ui::writing::review(&text, args.iter().any(|a| a == "--whole-document"))?;
            #[cfg(all(feature = "native", any(windows, target_os = "macos")))]
            if args.get(1).map(String::as_str) == Some("assist") {
                return kanade_ui::native::review_window(findings);
            }
            println!("{}", serde_json::to_string_pretty(&findings)?);
            Ok(())
        }
        Some("projects") => projects::run(&args[2..]),
        Some("reload-projects") => {
            let parts: Vec<_> = args[2..].iter().map(String::as_str).collect();
            check_project_reload(&kanade_ui::manage(reload_request(&parts)?)?)
        }
        Some("settings") => {
            let parts: Vec<_> = args[2..].iter().map(String::as_str).collect();
            if let Some(path) = settings_file(&parts)? {
                use std::io::Read;
                let mut bytes = vec![];
                std::fs::File::open(path)?
                    .take(65537)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > 65536 {
                    bail!("settings file exceeds its limit");
                }
                // The file is saved by now. The worker may take the input
                // settings later than that.
                let saved = kanade_ui::save_document(serde_json::from_slice(&bytes)?)?;
                if saved.loading_projects {
                    eprintln!(
                        "Saved. The engine is still looking at the approved folders. Project terms appear once it has finished."
                    );
                }
                match saved.reach {
                    kanade_ui::Reach::Applied => {}
                    kanade_ui::Reach::Deferred => eprintln!(
                        "Saved. Input and suggestion settings take effect when the current composition ends."
                    ),
                    kanade_ui::Reach::Failed => eprintln!(
                        "Saved. The replacement conversion worker will start with the saved input and suggestion settings."
                    ),
                    kanade_ui::Reach::Unconfirmed => eprintln!(
                        "Saved. The engine has not confirmed the input and suggestion settings yet."
                    ),
                }
            }
            let (settings, stores) = kanade_ui::settings_document()?;
            if stores.settings_problem == StoreProblem::Unavailable {
                eprintln!(
                    "The settings file {} cannot be opened. The engine keeps every optional feature off and saves no settings until it can, and tries again by itself.",
                    stores.settings_file
                );
            } else if stores.settings == StoreState::Unreadable {
                eprintln!(
                    "The settings file {} cannot be read. The engine keeps every optional feature off and saves no settings until it can.",
                    stores.settings_file
                );
            }
            println!("{}", serde_json::to_string_pretty(&settings)?);
            Ok(())
        }
        Some("dictionary") => dictionary::run(&args[2..]),
        Some("models") => kanade_ui::models::run(&args[2..]),
        Some("learning") => {
            let parts: Vec<_> = args[2..].iter().map(String::as_str).collect();
            let request = learning_request(&parts)?;
            let (result, stores) = kanade_ui::manage_with_stores(request)?;
            if stores.learning_problem == StoreProblem::Unavailable {
                eprintln!(
                    "The learning store {} cannot be opened. Kanade learns nothing until it can, and the engine tries again by itself.",
                    stores.learning_file
                );
            } else if stores.learning == StoreState::Unreadable {
                eprintln!(
                    "The learning store {} cannot be read. Kanade learns nothing and leaves the file unchanged until it is started again.",
                    stores.learning_file
                );
            }
            if result.get("cleared") == Some(&serde_json::Value::Bool(false)) {
                bail!("learning could not be cleared: {}", result["reason"]);
            }
            if stores.learning_save_failed {
                eprintln!(
                    "The latest change to the learning records could not be saved and was dropped. Check the free space of the disk and whether another program keeps learning.json open."
                );
            }
            if stores.learning_journal_skipped {
                eprintln!(
                    "Some of what was learned last was not read, because learning.json has another modification time than learning.json.journal names. Copy both files again in a way that keeps their times. What was not read is not removed: the next change keeps it as learning.json.journal.skipped."
                );
            }
            if let Some(limit) = kanade_ui::learning::full(&result) {
                eprintln!(
                    "The learning store is full. It holds at most {limit} records and 4 MiB. New records replace those chosen least often, the oldest first."
                );
            }
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
        None => {
            #[cfg(all(feature = "native", any(windows, target_os = "macos")))]
            {
                #[cfg(windows)]
                release_own_console();
                kanade_ui::native::run()
            }
            #[cfg(not(all(feature = "native", any(windows, target_os = "macos"))))]
            {
                bail!("run the native settings window with mise run ui")
            }
        }
        _ => bail!(usage()),
    }
}

fn usage() -> String {
    format!(
        "usage: kanade-ui [settings [set FILE]|projects COMMAND|reload-projects|models COMMAND|dictionary [list|edit|status|cancel|promote]|{LEARNING_USAGE}]"
    )
}

/// An argument that is not used, such as `--help`, must not let the command
/// run as if it had been left out.
fn reload_request(args: &[&str]) -> Result<Manage> {
    if !args.is_empty() {
        bail!(usage());
    }
    Ok(Manage {
        action: Action::ReloadProjects as i32,
        ..Default::default()
    })
}

/// The file that `settings set` saves. None shows the settings in force.
fn settings_file<'a>(args: &[&'a str]) -> Result<Option<&'a str>> {
    match args {
        [] => Ok(None),
        ["set", path] if !matches!(*path, "--help" | "-h") => Ok(Some(path)),
        _ => bail!(usage()),
    }
}

const LEARNING_USAGE: &str =
    "learning [list [OFFSET]|delete ID|clear|block READING|blocked [OFFSET]|unblock READING]";

enum LearningCommand<'a> {
    List(Action, u32),
    Delete(NonZeroU64),
    Clear(Action),
    Reading(Action, &'a str),
}

fn parse_learning<'a>(args: &[&'a str]) -> Result<LearningCommand<'a>> {
    Ok(match args {
        [] | ["list"] | ["list", _] | ["blocked"] | ["blocked", _] => {
            let action = if args.first() == Some(&"blocked") {
                Action::ListBlockedReadings
            } else {
                Action::ListLearning
            };
            let offset = args
                .get(1)
                .map(|value| value.parse())
                .transpose()
                .map_err(|_| anyhow!("invalid learning page offset"))?
                .unwrap_or(0);
            LearningCommand::List(action, offset)
        }
        ["delete", id] => LearningCommand::Delete(
            id.parse()
                .map_err(|_| anyhow!("a nonzero record ID is required"))?,
        ),
        ["clear"] => LearningCommand::Clear(Action::ClearLearning),
        [command @ ("block" | "unblock"), reading] => {
            kanade_engine::server::block_reading_key(reading)
                .map_err(|_| anyhow!("a kana reading of at most 256 bytes is required"))?;
            let action = if *command == "block" {
                Action::BlockReading
            } else {
                Action::UnblockReading
            };
            LearningCommand::Reading(action, reading)
        }
        _ => bail!("usage: kanade-ui {LEARNING_USAGE}"),
    })
}

fn learning_request(args: &[&str]) -> Result<Manage> {
    Ok(match parse_learning(args)? {
        LearningCommand::List(action, offset) => Manage {
            action: action as i32,
            offset,
            ..Default::default()
        },
        LearningCommand::Delete(id) => Manage {
            action: Action::DeleteLearning as i32,
            record_id: id.get(),
            ..Default::default()
        },
        LearningCommand::Clear(action) => Manage {
            action: action as i32,
            ..Default::default()
        },
        LearningCommand::Reading(action, reading) => Manage {
            action: action as i32,
            json: serde_json::to_string(reading)?,
            ..Default::default()
        },
    })
}

fn check_project_reload(reply: &serde_json::Value) -> Result<()> {
    projects::readable(reply.clone())?;
    match reply["reloaded"].as_bool() {
        Some(true) => Ok(()),
        // The engine goes on with it by itself.
        Some(false) if reply["reason"] == "loading" => bail!(
            "The engine is still looking at the approved folders. Their dictionaries take effect once it has finished. Run `kanade-ui reload-projects` again to confirm."
        ),
        Some(false) => bail!(
            "The engine could not load all project dictionaries. Run `kanade-ui reload-projects` again when the files are readable."
        ),
        None => bail!("invalid project reload response"),
    }
}

#[test]
fn project_reload_requires_confirmation_and_explains_how_to_retry() {
    use serde_json::json;
    check_project_reload(&json!({"reloaded": true})).unwrap();
    let error = check_project_reload(&json!({"reloaded": false})).unwrap_err();
    assert!(error.to_string().contains("kanade-ui reload-projects"));
    let loading = json!({"reloaded": false, "reason": "loading"});
    let error = check_project_reload(&loading).unwrap_err().to_string();
    assert!(error.contains("still looking") && error.contains("kanade-ui reload-projects"));
    let unreadable =
        json!({"reloaded": false, "reason": "approvals_unreadable", "file": "example.json"});
    let error = check_project_reload(&unreadable).unwrap_err().to_string();
    assert!(error.contains("example.json") && error.contains("approve the projects again"));
    assert!(check_project_reload(&json!({})).is_err());
    assert!(check_project_reload(&json!({"reloaded": "true"})).is_err());
}

#[test]
fn reloading_and_settings_refuse_arguments_they_do_not_use() {
    assert_eq!(
        reload_request(&[]).unwrap().action(),
        Action::ReloadProjects
    );
    for args in [&["--help"][..], &["-h"], &["sample"]] {
        let error = reload_request(args).unwrap_err();
        assert!(error.to_string().starts_with("usage: kanade-ui"));
    }
    assert_eq!(settings_file(&[]).unwrap(), None);
    assert_eq!(
        settings_file(&["set", "settings.json"]).unwrap(),
        Some("settings.json")
    );
    for args in [
        &["--help"][..],
        &["-h"],
        &["show"],
        &["set"],
        &["set", "--help"],
        &["set", "-h"],
        // The file is not saved on the way to an argument that asks for help.
        &["set", "settings.json", "--help"],
        &["set", "settings.json", "extra"],
    ] {
        let error = settings_file(args).unwrap_err();
        assert!(error.to_string().starts_with("usage: kanade-ui"));
    }
}

#[test]
fn learning_clears_require_the_exact_command() {
    assert_eq!(
        learning_request(&["clear"]).unwrap().action(),
        Action::ClearLearning
    );
    for extra in ["--help", "extra"] {
        let error = learning_request(&["clear", extra]).unwrap_err();
        assert!(error.to_string().contains("usage: kanade-ui learning"));
    }
}

#[test]
fn learning_list_passes_the_offset_for_each_page() {
    for (args, offset) in [
        (&[][..], 0),
        (&["list"], 0),
        (&["list", "0"], 0),
        (&["list", "50"], 50),
        (&["list", "100"], 100),
    ] {
        let request = learning_request(args).unwrap();
        assert_eq!(request.action(), Action::ListLearning);
        assert_eq!(request.offset, offset);
    }
    for offset in ["-1", "4294967296", "--help"] {
        assert!(learning_request(&["list", offset]).is_err());
    }
    assert!(learning_request(&["list", "50", "extra"]).is_err());
}

#[test]
fn learning_blocked_and_unblock_require_exact_arguments() {
    for (args, offset) in [(&["blocked"][..], 0), (&["blocked", "50"], 50)] {
        let request = learning_request(args).unwrap();
        assert_eq!(request.action(), Action::ListBlockedReadings);
        assert_eq!(request.offset, offset);
    }
    let unblock = learning_request(&["unblock", "ｶﾅ"]).unwrap();
    assert_eq!(unblock.action(), Action::UnblockReading);
    assert_eq!(unblock.json, r#""ｶﾅ""#);
    for args in [
        &["blocked", "50", "extra"][..],
        &["blocked", "--help"],
        &["blocked", "-1"],
        &["blocked", "4294967296"],
        &["unblock"],
        &["unblock", "かな", "extra"],
    ] {
        assert!(learning_request(args).is_err());
    }
    for action in ["block", "unblock"] {
        for reading in [
            "",
            " ",
            "--help",
            "kousei",
            "かなa",
            "構成",
            &"あ".repeat(86),
        ] {
            let error = learning_request(&[action, reading]).unwrap_err();
            assert!(!error.to_string().contains("kousei"));
        }
    }
}

#[test]
fn learning_edits_require_one_valid_argument() {
    let delete = learning_request(&["delete", "42"]).unwrap();
    assert_eq!(delete.action(), Action::DeleteLearning);
    assert_eq!(delete.record_id, 42);
    let block = learning_request(&["block", "かな"]).unwrap();
    assert_eq!(block.action(), Action::BlockReading);
    assert_eq!(block.json, r#""かな""#);

    for args in [
        &["delete"][..],
        &["delete", "0"],
        &["delete", "--help"],
        &["delete", "42", "extra"],
        &["block"],
        &["block", ""],
        &["block", "   "],
        &["block", "-h"],
        &["block", "--help"],
        &["block", &"あ".repeat(86)],
        &["block", "かな", "extra"],
        &["unknown"],
    ] {
        assert!(learning_request(args).is_err());
    }
}
