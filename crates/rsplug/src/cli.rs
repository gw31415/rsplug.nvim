use crate::{rsplug, sync::DEFAULT_APP_DIR, toml_error::Error};
use std::{io::Write, path::Path};

#[derive(usage::Cli, Debug)]
#[usage(bin = "rsplug", unknown_flags = "error", args_override_self = false)]
pub(super) struct StandaloneArgs {
    #[usage(long, value_enum, value_name = "SHELL", value_optional, exclusive)]
    pub(super) completion: Option<Option<CompletionShell>>,
    #[usage(long, exclusive)]
    pub(super) man: bool,
    #[usage(long, exclusive)]
    pub(super) list_generations: bool,
    #[usage(long, value_name = "ID", exclusive)]
    pub(super) switch_generation: Option<String>,
    /// Name and retain a generation (NAME=ID, or NAME for current)
    #[usage(long, value_name = "NAME=ID", exclusive)]
    pub(super) alias: Option<String>,
    /// Remove a generation alias without changing the active generation
    #[usage(long, value_name = "NAME", exclusive)]
    pub(super) unalias: Option<String>,
    #[usage(arg)]
    pub(super) config_files: Vec<String>,
}

#[derive(usage::ValueEnum, Debug, Clone, Copy)]
pub(super) enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Nu,
    #[usage(name = "powershell")]
    PowerShell,
}

impl From<CompletionShell> for usage::complete::Shell {
    fn from(shell: CompletionShell) -> Self {
        match shell {
            CompletionShell::Bash => Self::Bash,
            CompletionShell::Zsh => Self::Zsh,
            CompletionShell::Fish => Self::Fish,
            CompletionShell::Nu => Self::Nu,
            CompletionShell::PowerShell => Self::PowerShell,
        }
    }
}

impl CompletionShell {
    pub(super) fn detect() -> Result<Self, Option<String>> {
        let shell = std::env::var_os("SHELL");
        let name = shell
            .as_deref()
            .and_then(|value| Path::new(value).file_name())
            .and_then(|value| value.to_str());

        match name {
            Some("bash") => Ok(Self::Bash),
            Some("zsh") => Ok(Self::Zsh),
            Some("fish") => Ok(Self::Fish),
            Some("nu") => Ok(Self::Nu),
            Some("pwsh" | "pwsh.exe" | "powershell" | "powershell.exe") => Ok(Self::PowerShell),
            _ => Err(shell.map(|value| value.to_string_lossy().into_owned())),
        }
    }
}

/// 設定ファイルを読まずに完結するモード（`--completion`/`--man`/世代操作）か。
/// これらは `RSPLUG_CONFIG_FILES` を無視するため、通常の引数解析より先に判定する。
pub(super) fn standalone_mode_requested() -> bool {
    std::env::args_os()
        .skip(1)
        .take_while(|arg| arg != "--")
        .any(|arg| {
            let arg = arg.to_string_lossy();
            ["--man", "--list-generations"].contains(&arg.as_ref())
                || [
                    "--completion",
                    "--switch-generation",
                    "--alias",
                    "--unalias",
                ]
                .iter()
                .any(|flag| arg == *flag || arg.starts_with(&format!("{flag}=")))
        })
}

/// 経過時間を `--list-generations` 用に丸めて表す。
fn format_age(published: Option<std::time::SystemTime>) -> String {
    let Some(elapsed) = published.and_then(|time| time.elapsed().ok()) else {
        return "-".to_string();
    };
    let secs = elapsed.as_secs();
    match secs {
        0..60 => "just now".to_string(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

pub(super) async fn list_generations() -> Result<(), Error> {
    let generations = rsplug::pack_plan::list_generations(DEFAULT_APP_DIR.as_path()).await?;
    let mut stdout = std::io::stdout().lock();
    if generations.is_empty() {
        writeln!(stdout, "no retained generations")?;
        return Ok(());
    }
    for generation in generations {
        let mut notes = Vec::new();
        if generation.current {
            notes.push("current".to_string());
        }
        if !generation.bootable {
            notes.push("incomplete or damaged generation".to_string());
        }
        if !generation.aliases.is_empty() {
            notes.push(format!("aliases: {}", generation.aliases.join(", ")));
        }
        match generation.in_use {
            0 => {}
            1 => notes.push("in use by 1 Neovim".to_string()),
            n => notes.push(format!("in use by {n} Neovims")),
        }
        writeln!(
            stdout,
            "{} {}  {:>3} packages  {:>9}{}",
            if generation.current { '*' } else { ' ' },
            generation.id,
            generation.packages,
            format_age(generation.published),
            if notes.is_empty() {
                String::new()
            } else {
                format!("  ({})", notes.join(", "))
            },
        )?;
    }
    Ok(())
}
