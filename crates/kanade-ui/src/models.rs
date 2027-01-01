//! Explicit local model controls. Importing a model requires both consents.
use anyhow::{Context as _, Result, bail, ensure};
use kanade_ipc::{Manage, manage::Action};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[derive(Clone, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub license: String,
    pub license_url: String,
    pub source_url: String,
    pub attribution: String,
    pub terms_sha256: String,
    pub profile: Option<String>,
    pub profile_sha256: Option<String>,
}
#[derive(Clone, Deserialize)]
pub struct Job {
    pub phase: String,
    pub error: String,
    #[serde(default)]
    pub copied: u8,
}
#[derive(Clone, Deserialize)]
pub struct InstalledModel {
    pub id: String,
    /// The name of the model the file is. None when the file is not a model
    /// this version registers, even under the same ID.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub consent_current: bool,
}
impl InstalledModel {
    /// How the settings name the installed file.
    pub fn label(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| format!("{}（同梱のモデルとは別のファイル）", self.id))
    }
}
#[derive(Clone, Deserialize)]
pub struct Status {
    pub ready: bool,
    pub enabled: bool,
    /// `available`, `missing` or `unsupported`. Only the first lets the
    /// model be switched on.
    pub runtime: String,
    pub state: String,
    pub reason: String,
    pub catalog: Vec<CatalogEntry>,
    pub installed: Option<InstalledModel>,
    pub job: Option<Job>,
}

impl Status {
    pub fn catalog_entry(&self) -> Option<&CatalogEntry> {
        self.catalog
            .iter()
            .find(|model| self.has_consent(model))
            .or_else(|| self.catalog.first())
    }
    pub fn has_consent(&self, model: &CatalogEntry) -> bool {
        self.installed
            .as_ref()
            .is_some_and(|installed| installed.id == model.id && installed.consent_current)
    }
    pub fn needs_import(&self) -> bool {
        self.catalog_entry()
            .is_none_or(|model| !self.has_consent(model))
            || matches!(self.reason.as_str(), "model_missing" | "model_changed")
    }
    pub fn busy(&self) -> bool {
        self.state == "loading"
            || self
                .job
                .as_ref()
                .is_some_and(|job| !matches!(job.phase.as_str(), "done" | "failed"))
    }
    pub fn can_retry_removal(&self) -> bool {
        self.reason == "removal_failed" && !self.busy()
    }
    pub fn message(&self) -> &'static str {
        if self.can_retry_removal() {
            return "モデルの削除を完了できませんでした。ファイルへのアクセスを確認して、削除を再試行してください。";
        }
        if self.state == "loading" {
            return "AI変換の設定を読み込んでいます。";
        }
        // Neither trying again nor an update helps, whatever else is wrong.
        if self.runtime == "unsupported" {
            return "このPCのCPUはAI変換に対応していません。AVX2などの命令が必要です。通常の変換はそのまま使えます。";
        }
        if self.runtime == "missing" {
            return "推論プログラムが見つかりません。Kanadeを更新してください。";
        }
        if let Some(job) = &self.job {
            match job.phase.as_str() {
                "queued" => return "モデルの処理を準備しています。",
                "copying" => return "モデルを取り込んでいます。",
                "hashing" => return "モデルの内容を確認しています。",
                "starting_runtime" => return "推論プログラムを起動しています。",
                "tokenizer" => return "モデルの文字処理を検証しています。",
                "bounds" => return "モデルの処理量の上限を検証しています。",
                "ranking" | "timing" => return "候補の評価結果と応答時間を検証しています。",
                "activating" => return "AI変換をオンにする設定を保存しています。",
                "failed" => {
                    return match job.error.as_str() {
                        "activation_failed" if self.enabled && self.ready => "AI変換はオンです。",
                        "activation_failed" => {
                            "AI変換の設定を保存できませんでした。もう一度お試しください。"
                        }
                        "source_unreadable" => {
                            "モデルのファイルを読み込めませんでした。ファイルを確認してもう一度お試しください。"
                        }
                        "storage" => {
                            "モデルを保存できませんでした。空き容量とアクセス権を確認してください。"
                        }
                        "model_mismatch" => {
                            "対応するモデルと内容が一致しません。配布元とファイルを確認してください。"
                        }
                        "tokenizer_mismatch" => {
                            "モデルの文字処理が一致しません。このモデルは有効にできません。"
                        }
                        "quality_gate" => {
                            "候補の評価または応答時間が基準を満たしません。このモデルは有効にできません。"
                        }
                        "consent_required" => {
                            "利用条件が更新されています。内容を確認し、同意して取り込み直してください。"
                        }
                        _ => "モデルの準備に失敗しました。もう一度お試しください。",
                    };
                }
                _ => {}
            }
        }
        if self.ready {
            return if self.enabled {
                "検証済みのモデルで、変換候補を文脈に合わせて並べ替えます。"
            } else {
                "同意と検証は完了しています。いつでもAI変換をオンにできます。"
            };
        }
        match self.state.as_str() {
            "not_installed" => "利用条件に同意すると、モデルの準備を始めます。",
            "qualifying" => "モデルを検証しています。通常の変換はそのまま使えます。",
            _ if self.reason == "model_unsupported" => {
                "導入済みのモデルはこのバージョンで利用できません。対応モデルを取り込み直してください。"
            }
            _ if self.reason == "consent_changed" => {
                "利用条件が更新されています。内容を確認し、同意して取り込み直してください。"
            }
            _ if self.reason == "model_changed" => {
                "モデルが変更されています。対応するファイルを導入し直してください。"
            }
            _ if matches!(
                self.reason.as_str(),
                "runtime_changed" | "prompt_changed" | "profile_changed"
            ) =>
            {
                "更新後のモデルを検証するには「有効にする」を選んでください。"
            }
            _ if self.reason == "worker_failed" => {
                "モデルの処理が停止しました。「有効にする」を選ぶと、もう一度検証します。"
            }
            _ => "「有効にする」を選ぶと、モデルを検証します。",
        }
    }
}
pub fn status() -> Result<Status> {
    Ok(serde_json::from_value(request(
        Action::LlmStatus,
        serde_json::Value::Null,
    )?)?)
}
fn request(action: Action, value: serde_json::Value) -> Result<serde_json::Value> {
    crate::manage(Manage {
        action: action as i32,
        json: if value.is_null() {
            String::new()
        } else {
            serde_json::to_string(&value)?
        },
        ..Default::default()
    })
}
pub fn import(
    path: &Path,
    model: &CatalogEntry,
    license: bool,
    local: bool,
) -> Result<serde_json::Value> {
    request(
        Action::LlmImport,
        import_payload(path, model, license, local)?,
    )
}
fn import_payload(
    path: &Path,
    model: &CatalogEntry,
    license: bool,
    local: bool,
) -> Result<serde_json::Value> {
    ensure!(path.is_absolute(), "model path must be absolute");
    ensure!(
        license && local,
        "model license and local processing consent are required"
    );
    #[derive(Serialize)]
    struct Import<'a> {
        path: &'a Path,
        model: &'a str,
        license: &'a str,
        terms_sha256: &'a str,
        accept_license: bool,
        accept_local_processing: bool,
    }
    Ok(serde_json::to_value(Import {
        path,
        model: &model.id,
        license: &model.license,
        terms_sha256: &model.terms_sha256,
        accept_license: license,
        accept_local_processing: local,
    })?)
}
pub fn import_and_activate(path: &Path, model: &CatalogEntry) -> Result<serde_json::Value> {
    request(
        Action::LlmImport,
        serde_json::json!({"import_and_activate": import_payload(path, model, true, true)?}),
    )
}
pub fn qualify_and_activate() -> Result<serde_json::Value> {
    request(Action::LlmQualify, serde_json::json!({"activate": true}))
}
pub fn set_enabled(enabled: bool) -> Result<serde_json::Value> {
    request(
        Action::SetSettings,
        serde_json::json!({"changes": {"llm": enabled}}),
    )
}

pub fn qualify() -> Result<serde_json::Value> {
    request(Action::LlmQualify, serde_json::json!({}))
}
pub fn remove() -> Result<serde_json::Value> {
    request(Action::LlmRemove, serde_json::json!({}))
}
const USAGE: &str = "usage: kanade-ui models [status|bundled-terms|import FILE [--model ID] --accept-license --accept-local-processing|activate FILE --accept-terms SHA256|qualify|remove]";

#[derive(Debug, PartialEq, Eq)]
enum Command<'a> {
    Status,
    BundledTerms,
    Activate {
        path: &'a Path,
        terms: &'a str,
    },
    Import {
        path: &'a Path,
        model: Option<&'a str>,
    },
    Qualify,
    Remove,
}
fn command(args: &[String]) -> Result<Command<'_>> {
    match args.first().map(String::as_str) {
        None => Ok(Command::Status),
        Some("status") if args.len() == 1 => Ok(Command::Status),
        Some("bundled-terms") if args.len() == 1 => Ok(Command::BundledTerms),
        Some("qualify") if args.len() == 1 => Ok(Command::Qualify),
        Some("remove") if args.len() == 1 => Ok(Command::Remove),
        Some("activate") => match &args[1..] {
            [file, flag, digest]
                if Path::new(file).is_absolute()
                    && flag == "--accept-terms"
                    && kanade_llm::profile::is_sha256(digest) =>
            {
                Ok(Command::Activate {
                    path: Path::new(file),
                    terms: digest,
                })
            }
            _ => bail!(USAGE),
        },
        Some("import") => {
            let mut path = None;
            let mut model = None;
            let mut license = false;
            let mut local = false;
            let mut args = args[1..].iter();
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--model" => {
                        ensure!(model.is_none(), "model option specified twice");
                        let value = args
                            .next()
                            .filter(|id| !id.is_empty() && !id.starts_with('-'));
                        model = Some(
                            value
                                .ok_or_else(|| anyhow::anyhow!("model ID required"))?
                                .as_str(),
                        );
                    }
                    "--accept-license" => {
                        ensure!(!license, "license consent specified twice");
                        license = true;
                    }
                    "--accept-local-processing" => {
                        ensure!(!local, "local processing consent specified twice");
                        local = true;
                    }
                    value if !value.starts_with('-') && path.is_none() => {
                        path = Some(Path::new(value))
                    }
                    _ => bail!(USAGE),
                }
            }
            let path = path.ok_or_else(|| anyhow::anyhow!("model path required"))?;
            ensure!(path.is_absolute(), "model path must be absolute");
            ensure!(
                license && local,
                "model license and local processing consent are required"
            );
            Ok(Command::Import { path, model })
        }
        _ => bail!(USAGE),
    }
}
fn catalog_model<'a>(catalog: &'a [CatalogEntry], id: Option<&str>) -> Result<&'a CatalogEntry> {
    if let Some(id) = id {
        return catalog
            .iter()
            .find(|model| model.id == id)
            .ok_or_else(|| anyhow::anyhow!("unsupported model ID"));
    }
    ensure!(
        catalog.len() <= 1,
        "multiple models available; select one with --model ID"
    );
    catalog
        .first()
        .ok_or_else(|| anyhow::anyhow!("no supported model"))
}
/// Wait for startup or an existing job before changing anything. After our request,
/// confirm both the saved preference and qualification for the terms the installer showed.
fn activate(path: &Path, terms: &str) -> Result<()> {
    let start = Instant::now();
    eprintln!("変換エンジンの起動を待っています");
    activate_with(
        terms,
        || start.elapsed(),
        std::thread::sleep,
        status,
        |state, model| {
            if state.ready && state.has_consent(model) {
                set_enabled(true)
            } else if state.has_consent(model) && !state.needs_import() {
                qualify_and_activate()
            } else {
                import_and_activate(path, model)
            }
        },
    )
}

fn activate_with(
    terms: &str,
    elapsed: impl Fn() -> Duration,
    mut pause: impl FnMut(Duration),
    mut read: impl FnMut() -> Result<Status>,
    mut send: impl FnMut(&Status, &CatalogEntry) -> Result<serde_json::Value>,
) -> Result<()> {
    let mut state = kanade_ipc::wait_for_engine(&elapsed, &mut pause, |_| read())
        .context("model activation could not connect to the engine before the startup deadline")?;
    let mut requested = false;
    loop {
        let model = state
            .catalog
            .iter()
            .find(|model| model.terms_sha256 == terms)
            .ok_or_else(|| {
                anyhow::anyhow!("the installed model differs from the accepted terms")
            })?;
        if !state.busy() {
            if state.ready && state.has_consent(model) && state.enabled {
                return Ok(());
            }
            ensure!(!requested, "{}", state.message());
            let response = send(&state, model)?;
            requested = match response["result"].as_str() {
                Some("started") => true,
                Some("busy") => false,
                _ if response["saved"] == true => true,
                _ => bail!("the engine refused model activation"),
            };
        }
        let remaining = Duration::from_secs(180).saturating_sub(elapsed());
        ensure!(!remaining.is_zero(), "model preparation timed out");
        pause(Duration::from_millis(400).min(remaining));
        // Only a known "busy" response permits another request. A lost
        // response or a failed status check never repeats a mutation.
        state = read()?;
    }
}

pub fn run(args: &[String]) -> Result<()> {
    let result = match command(args)? {
        Command::BundledTerms => {
            let [model] = kanade_llm::profile::CATALOG else {
                bail!("expected one bundled model");
            };
            serde_json::json!({
                "name": model.name, "license": model.license, "license_url": model.license_url,
                "terms": kanade_llm::profile::terms(model),
                "terms_sha256": kanade_llm::profile::terms_sha256(model),
            })
        }
        Command::Status => request(Action::LlmStatus, serde_json::Value::Null)?,
        Command::Activate { path, terms } => return activate(path, terms),
        Command::Import { path, model } => {
            let state = status()?;
            import(path, catalog_model(&state.catalog, model)?, true, true)?
        }
        Command::Qualify => qualify()?,
        Command::Remove => remove()?,
    };
    if let Some(outcome) = result["result"].as_str() {
        ensure!(
            matches!(outcome, "started" | "removed" | "not_installed"),
            "model operation refused: {outcome}"
        );
    }
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Vec<CatalogEntry> {
        ["fixture-a", "fixture-b"]
            .into_iter()
            .map(|id| CatalogEntry {
                id: id.into(),
                name: id.into(),
                size: 1,
                license: "fixture".into(),
                license_url: "https://example.com/license".into(),
                source_url: "https://example.com/model".into(),
                attribution: "Example".into(),
                terms_sha256: format!("{id}-terms-v1"),
                profile: Some(format!("{id}-profile")),
                profile_sha256: Some(format!("{id}-profile-v1")),
            })
            .collect()
    }
    fn state() -> Status {
        Status {
            ready: false,
            enabled: false,
            runtime: "available".into(),
            state: "not_installed".into(),
            reason: "none".into(),
            catalog: catalog(),
            installed: None,
            job: None,
        }
    }
    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).into()).collect()
    }

    #[test]
    fn activation_waits_for_the_first_connection_and_never_replays_a_request() {
        use std::cell::Cell;
        for lost in [false, true] {
            let time = Cell::new(Duration::ZERO);
            let sends = Cell::new(0);
            let result = activate_with(
                "fixture-a-terms-v1",
                || time.get(),
                |d| time.set(time.get() + d),
                || {
                    ensure!(time.get() >= Duration::from_secs(31), "starting");
                    let mut current = state();
                    if sends.get() != 0 {
                        ensure!(!lost, "connection lost");
                        current.enabled = true;
                        current.ready = true;
                        current.installed = Some(InstalledModel {
                            id: "fixture-a".into(),
                            name: None,
                            consent_current: true,
                        });
                    }
                    Ok(current)
                },
                |_, _| {
                    sends.set(sends.get() + 1);
                    Ok(serde_json::json!({"result":"started"}))
                },
            );
            assert_eq!(result.is_err(), lost);
            assert_eq!(sends.get(), 1);
        }
    }

    #[test]
    fn startup_timeout_keeps_the_cause_and_never_sends_an_activation() {
        let time = std::cell::Cell::new(Duration::ZERO);
        let error = activate_with(
            "fixture-a-terms-v1",
            || time.get(),
            |d| time.set(time.get() + d),
            || bail!("not running"),
            |_, _| unreachable!(),
        )
        .unwrap_err();
        assert_eq!(time.get(), kanade_ipc::ENGINE_STARTUP_TIMEOUT);
        assert!(format!("{error:#}").contains("not running"));
    }

    #[test]
    fn status_displays_only_the_consent_saved_for_the_current_model() {
        let mut state = state();
        assert!(!state.has_consent(state.catalog_entry().unwrap()));
        state.installed = Some(
            serde_json::from_value(serde_json::json!({
                "id": "fixture-b", "name": "Fixture B", "consent_current": true
            }))
            .unwrap(),
        );
        // A freshly opened window has only the engine reply.
        assert_eq!(state.catalog_entry().unwrap().id, "fixture-b");
        assert!(state.has_consent(state.catalog_entry().unwrap()));
        assert!(!state.has_consent(&state.catalog[0]));
        assert!(!state.needs_import());
        state.reason = "model_missing".into();
        assert!(state.needs_import());
        assert!(state.has_consent(state.catalog_entry().unwrap()));
        state.installed.as_mut().unwrap().consent_current = false;
        assert!(state.needs_import());
        assert!(!state.has_consent(&state.catalog[1]));
    }
    #[test]
    fn a_processor_that_cannot_run_the_model_is_named_whatever_else_is_wrong() {
        let mut status = state();
        status.runtime = "unsupported".into();
        let named = |status: &Status| {
            let message = status.message();
            assert!(message.contains("CPU") && message.contains("対応していません"));
            // It has to be told from a failure that may pass.
            assert!(!message.contains("もう一度") && !message.contains("更新"));
        };
        // Nothing was tried yet, and a version before this one left the
        // setting on with a model that was replaced since.
        named(&status);
        status.enabled = true;
        for reason in ["runtime_unsupported", "model_changed", "consent_changed"] {
            status.state = "installed".into();
            status.reason = reason.into();
            named(&status);
        }
        // The user asked all the same.
        status.job = Some(Job {
            phase: "failed".into(),
            error: "runtime_unsupported".into(),
            copied: 0,
        });
        named(&status);
        // Any other failure keeps the advice to try again.
        status.runtime = "available".into();
        status.job.as_mut().unwrap().error = "worker_failed".into();
        assert!(status.message().contains("もう一度"));
        // Reading the records comes first, and so does a file left behind.
        status.runtime = "unsupported".into();
        status.state = "loading".into();
        assert!(status.message().contains("読み込んでいます"));
        status.state = "faulted".into();
        status.reason = "removal_failed".into();
        assert!(status.message().contains("削除を再試行"));
    }
    #[test]
    fn removal_retry_does_not_require_a_readable_install_record_or_a_worker() {
        let mut status = state();
        assert!(!status.can_retry_removal());
        status.state = "faulted".into();
        status.reason = "removal_failed".into();
        status.runtime = "missing".into();
        assert!(status.can_retry_removal());
        assert!(status.message().contains("削除を再試行"));
        status.installed = Some(serde_json::from_str(r#"{"id":"fixture-a"}"#).unwrap());
        assert!(status.can_retry_removal());
        status.job = Some(Job {
            phase: "queued".into(),
            error: "none".into(),
            copied: 0,
        });
        assert!(!status.can_retry_removal());
    }
    #[test]
    fn an_installed_file_is_named_only_as_the_model_it_is() {
        let registered: InstalledModel =
            serde_json::from_str(r#"{"id":"fixture-a","name":"Fixture A"}"#).unwrap();
        assert_eq!(registered.label(), "Fixture A");
        // A previous version's file under the same ID is not named after the
        // model of this version.
        let previous: InstalledModel =
            serde_json::from_str(r#"{"id":"fixture-a","name":null}"#).unwrap();
        assert_eq!(
            previous.label(),
            "fixture-a（同梱のモデルとは別のファイル）"
        );
        let older_engine: InstalledModel = serde_json::from_str(r#"{"id":"fixture-a"}"#).unwrap();
        assert_eq!(older_engine.name, None);
    }
    #[test]
    fn command_line_requires_an_unambiguous_registered_model() {
        let catalog = catalog();
        assert!(catalog_model(&catalog, None).is_err());
        assert_eq!(
            catalog_model(&catalog, Some("fixture-b")).unwrap().id,
            "fixture-b"
        );
        assert!(catalog_model(&catalog, Some("unknown")).is_err());
        assert!(catalog_model(&[], None).is_err());
        assert_eq!(catalog_model(&catalog[..1], None).unwrap().id, "fixture-a");
    }
    #[test]
    fn import_command_binds_the_explicit_model_and_both_consents() {
        let path = std::env::temp_dir().join("model.gguf");
        let path = path.to_str().unwrap();
        let values = args(&[
            "import",
            path,
            "--model",
            "fixture-b",
            "--accept-license",
            "--accept-local-processing",
        ]);
        assert_eq!(
            command(&values).unwrap(),
            Command::Import {
                path: Path::new(path),
                model: Some("fixture-b")
            }
        );
        let values = args(&[
            "import",
            path,
            "--accept-license",
            "--accept-local-processing",
        ]);
        assert_eq!(
            command(&values).unwrap(),
            Command::Import {
                path: Path::new(path),
                model: None
            }
        );
    }
    #[test]
    fn invalid_imports_are_rejected_before_contacting_the_engine() {
        let path = std::env::temp_dir().join("model.gguf");
        let path = path.to_str().unwrap();
        for values in [
            args(&["import", path]),
            args(&["import", path, "--accept-license"]),
            args(&[
                "import",
                "relative.gguf",
                "--accept-license",
                "--accept-local-processing",
            ]),
            args(&[
                "import",
                path,
                "--model",
                "--accept-license",
                "--accept-local-processing",
            ]),
            args(&[
                "import",
                path,
                "--model",
                "a",
                "--model",
                "b",
                "--accept-license",
                "--accept-local-processing",
            ]),
            args(&[
                "import",
                path,
                "--accept-license",
                "--accept-license",
                "--accept-local-processing",
            ]),
            args(&[
                "import",
                path,
                "--accept-license",
                "--accept-local-processing",
                "--unknown",
            ]),
            args(&[
                "import",
                path,
                path,
                "--accept-license",
                "--accept-local-processing",
            ]),
            args(&["remove", "--force"]),
        ] {
            assert!(command(&values).is_err());
        }
    }

    #[test]
    fn installer_activation_requires_the_accepted_terms_digest_and_an_absolute_file() {
        let file = std::env::temp_dir().join("model.gguf");
        let file = file.to_str().unwrap();
        let digest = "1".repeat(64);
        assert_eq!(
            command(&args(&["activate", file, "--accept-terms", &digest])).unwrap(),
            Command::Activate {
                path: Path::new(file),
                terms: &digest
            }
        );
        for values in [
            args(&["activate", file]),
            args(&["activate", file, "--accept-terms", "yes"]),
            args(&["activate", "relative.gguf", "--accept-terms", &digest]),
            args(&["activate", file, "--accept-terms", &digest, "extra"]),
        ] {
            assert!(command(&values).is_err());
        }
    }
}
