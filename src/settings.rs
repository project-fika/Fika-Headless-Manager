use anyhow::{Context, Result, bail};
use console::style;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use url::Url;

#[derive(Debug, Clone, Serialize)]
pub struct Settings {
    #[serde(rename = "ProfileId")]
    pub profile_id: String,

    #[serde(skip)]
    pub backend_url: Url,

    /// Preserves the exact original BackendUrl string (e.g. without a trailing slash) for EFT's `-config` arg.
    #[serde(rename = "BackendUrl")]
    pub backend_url_raw: String,

    #[serde(rename = "StartMinimized")]
    pub start_minimized: bool,

    #[serde(rename = "ExtraLogging")]
    pub extra_logging: bool,

    #[serde(rename = "Title", skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,

    /// Optional command used to launch `EscapeFromTarkov.exe` (e.g. `wine`, `wine64`, `/path/to/proton`).
    /// Primarily used on Linux; if omitted on Linux, `wine64`/`wine` is auto-detected.
    #[serde(rename = "Runner", skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,

    /// Optional arguments passed to `Runner` before `EscapeFromTarkov.exe` (e.g. `["run"]` for Proton).
    #[serde(rename = "RunnerArgs", skip_serializing_if = "Vec::is_empty")]
    pub runner_args: Vec<String>,
}

/// Raw case-insensitive intermediate representation.
#[derive(Debug, Deserialize)]
struct NormalizedSettings {
    #[serde(default)]
    profileid: Option<String>,
    #[serde(default)]
    backendurl: Option<String>,
    #[serde(default)]
    startminimized: bool,
    #[serde(default)]
    extralogging: bool,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    runner: Option<String>,
    #[serde(default)]
    runnerargs: Vec<String>,
}

impl Settings {
    pub fn from_json_str(contents: &str) -> Result<Self> {
        // Strip UTF-8 BOM if present (common in Windows-edited JSON files)
        let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
        let raw: Value = serde_json::from_str(contents).context("Invalid JSON in configuration")?;

        let obj = raw
            .as_object()
            .context("Configuration root must be a JSON object")?;

        // Lowercase all top-level keys for case-insensitive compatibility
        let mut lowered = Map::with_capacity(obj.len());
        for (k, v) in obj {
            lowered.insert(k.to_ascii_lowercase(), v.clone());
        }

        let norm: NormalizedSettings =
            serde_json::from_value(Value::Object(lowered)).context("Failed to parse configuration fields")?;

        let profile_id = norm
            .profileid
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .context("ProfileId was null or empty!")?;

        let backend_raw = norm
            .backendurl
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .context("BackendUrl was null or empty!")?;

        let backend_url = parse_backend_url(&backend_raw)?;

        let title = norm.title.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let runner = norm.runner.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());

        Ok(Self {
            profile_id,
            backend_url,
            backend_url_raw: backend_raw,
            start_minimized: norm.startminimized,
            extra_logging: norm.extralogging,
            title,
            runner,
            runner_args: norm.runnerargs,
        })
    }

    pub fn load(path: &Path) -> Result<Self> {
        let contents = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read '{}'", path.display()))?;
        Self::from_json_str(&contents)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(path, format!("{json}\n"))
            .with_context(|| format!("Failed to write '{}'", path.display()))?;
        Ok(())
    }
}

pub fn parse_backend_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).with_context(|| format!("Invalid BackendUrl '{raw}'"))?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        scheme => bail!("BackendUrl must use http or https scheme (got '{scheme}')"),
    }
}

/// Interactive setup wizard when `HeadlessConfig.json` is missing and stdin is a terminal.
pub fn run_setup_wizard(config_path: &Path) -> Result<Settings> {
    if !io::stdin().is_terminal() {
        bail!(
            "Unable to find the configuration file 'HeadlessConfig.json'.\n\
             Make sure that you have configured the headless correctly!"
        );
    }

    println!(
        "{}",
        style("Configuration file 'HeadlessConfig.json' was not found.").yellow()
    );
    if !prompt_yes_no("Would you like to create it now?", true)? {
        bail!(
            "Unable to find the configuration file 'HeadlessConfig.json'.\n\
             Make sure that you have configured the headless correctly!"
        );
    }

    println!();
    println!("{}", style("--- Fika Headless Configuration Wizard ---").cyan().bold());

    let (backend_url, backend_url_raw) = loop {
        let input = prompt_string("Backend URL", Some("https://127.0.0.1:6969"))?;
        match parse_backend_url(&input) {
            Ok(url) => break (url, input),
            Err(e) => println!("{}", style(format!("Invalid URL: {e}")).red()),
        }
    };

    let profile_id = loop {
        let input = prompt_string("Profile ID (headless account ID)", None)?;
        if !input.is_empty() {
            break input;
        }
        println!("{}", style("Profile ID cannot be empty.").red());
    };

    let title_raw = prompt_string("Custom window title (optional)", Some(""))?;
    let title = if title_raw.is_empty() {
        None
    } else {
        Some(title_raw)
    };

    let start_minimized = prompt_yes_no("Start minimized when running without graphics?", false)?;
    let extra_logging = prompt_yes_no("Enable extra logging (-logfile Headless.log)?", false)?;

    #[cfg(not(windows))]
    let (runner, runner_args) = {
        let runner_raw = prompt_string(
            "Linux runner command (leave empty to auto-detect wine64/wine)",
            Some(""),
        )?;
        if runner_raw.is_empty() {
            (None, Vec::new())
        } else {
            let args_raw = prompt_string(
                "Extra runner arguments before EscapeFromTarkov.exe (space-separated, optional)",
                Some(""),
            )?;
            let args = args_raw
                .split_whitespace()
                .map(ToString::to_string)
                .collect();
            (Some(runner_raw), args)
        }
    };

    #[cfg(windows)]
    let (runner, runner_args) = (None, Vec::new());

    let settings = Settings {
        profile_id,
        backend_url,
        backend_url_raw,
        start_minimized,
        extra_logging,
        title,
        runner,
        runner_args,
    };

    settings.save(config_path)?;
    println!(
        "{}",
        style(format!("Saved configuration to '{}'.", config_path.display())).green()
    );
    println!();

    Ok(settings)
}

fn prompt_string(label: &str, default: Option<&str>) -> Result<String> {
    let mut stdout = io::stdout();
    match default {
        Some(d) if !d.is_empty() => write!(stdout, "{label} [{d}]: ")?,
        _ => write!(stdout, "{label}: ")?,
    }
    stdout.flush()?;

    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let trimmed = line.trim();

    if trimmed.is_empty()
        && let Some(d) = default
    {
        return Ok(d.to_string());
    }
    Ok(trimmed.to_string())
}

fn prompt_yes_no(label: &str, default: bool) -> Result<bool> {
    let hint = if default { "Y/n" } else { "y/N" };
    loop {
        let mut stdout = io::stdout();
        write!(stdout, "{label} [{hint}]: ")?;
        stdout.flush()?;

        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        match line.trim().to_ascii_lowercase().as_str() {
            "" => return Ok(default),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => println!("{}", style("Please enter 'y' or 'n'.").yellow()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pascal_case_and_bom() {
        let json = "\u{feff}{\n  \"ProfileId\": \"6600112233445566778899aa\",\n  \"BackendUrl\": \"https://127.0.0.1:6969\",\n  \"StartMinimized\": true,\n  \"ExtraLogging\": false,\n  \"Title\": \"Dedicated 1\"\n}";
        let s = Settings::from_json_str(json).unwrap();
        assert_eq!(s.profile_id, "6600112233445566778899aa");
        assert_eq!(s.backend_url.as_str(), "https://127.0.0.1:6969/");
        assert!(s.start_minimized);
        assert!(!s.extra_logging);
        assert_eq!(s.title.as_deref(), Some("Dedicated 1"));
    }

    #[test]
    fn parses_camel_case_and_runner() {
        let json = r#"{
            "profileId": "abc123",
            "backendUrl": "http://10.0.0.5:6969",
            "runner": "proton",
            "runnerArgs": ["run"]
        }"#;
        let s = Settings::from_json_str(json).unwrap();
        assert_eq!(s.profile_id, "abc123");
        assert_eq!(s.runner.as_deref(), Some("proton"));
        assert_eq!(s.runner_args, vec!["run"]);
    }

    #[test]
    fn rejects_missing_required_fields() {
        assert!(Settings::from_json_str(r#"{"BackendUrl": "https://127.0.0.1:6969"}"#).is_err());
        assert!(Settings::from_json_str(r#"{"ProfileId": "abc"}"#).is_err());
        assert!(Settings::from_json_str(r#"{"ProfileId": "abc", "BackendUrl": "ftp://host"}"#).is_err());
    }
}
