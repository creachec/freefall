//! Safe target resolution for Windows `open "Target"`.
//!
//! Pure and OS-neutral so every security boundary is unit-tested on any OS.
//! Refuses dangerous URI schemes (`file:`, `javascript:`, `cmd:`, `ms-msdt:`),
//! credentials in URLs, shell metacharacters, and path traversal.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenKind {
    Url(String),
    Folder(PathBuf),
    App(String),
}

const KNOWN_APPS: &[(&str, &str)] = &[
    ("notepad", "notepad.exe"),
    ("calculator", "calc.exe"),
    ("calc", "calc.exe"),
    ("paint", "mspaint.exe"),
    ("explorer", "explorer.exe"),
    ("file explorer", "explorer.exe"),
    ("files", "explorer.exe"),
    ("terminal", "wt.exe"),
    ("windows terminal", "wt.exe"),
    ("chrome", "chrome.exe"),
    ("google chrome", "chrome.exe"),
    ("edge", "msedge.exe"),
    ("microsoft edge", "msedge.exe"),
    ("firefox", "firefox.exe"),
    ("brave", "brave.exe"),
    ("code", "code.cmd"),
    ("vs code", "code.cmd"),
    ("vscode", "code.cmd"),
    ("visual studio code", "code.cmd"),
    ("settings", "ms-settings:"),
    ("system settings", "ms-settings:"),
    ("task manager", "taskmgr.exe"),
    ("snipping tool", "snippingtool.exe"),
    ("spotify", "spotify.exe"),
    ("discord", "discord.exe"),
    ("obsidian", "obsidian.exe"),
    ("word", "winword.exe"),
    ("excel", "excel.exe"),
    ("powerpoint", "powerpnt.exe"),
    ("outlook", "outlook.exe"),
    // Brazilian Portuguese aliases
    ("bloco de notas", "notepad.exe"),
    ("notas", "notepad.exe"),
    ("calculadora", "calc.exe"),
    ("navegador", "chrome.exe"),
    ("configurações", "ms-settings:"),
    ("configuracoes", "ms-settings:"),
    ("explorador", "explorer.exe"),
    ("explorador de arquivos", "explorer.exe"),
    ("arquivos", "explorer.exe"),
    ("gerenciador de tarefas", "taskmgr.exe"),
    ("captura de tela", "snippingtool.exe"),
    ("ferramenta de captura", "snippingtool.exe"),
    ("prompt", "wt.exe"),
    ("powershell", "wt.exe"),
];

const KNOWN_FOLDERS: &[(&str, &str)] = &[
    ("downloads", "Downloads"),
    ("documents", "Documents"),
    ("desktop", "Desktop"),
    ("pictures", "Pictures"),
    ("music", "Music"),
    ("videos", "Videos"),
    ("home", ""),
    // Brazilian Portuguese aliases
    ("área de trabalho", "Desktop"),
    ("area de trabalho", "Desktop"),
    ("documentos", "Documents"),
    ("imagens", "Pictures"),
    ("fotos", "Pictures"),
    ("músicas", "Music"),
    ("musicas", "Music"),
    ("vídeos", "Videos"),
    ("videos", "Videos"),
    ("pasta pessoal", ""),
    ("início", ""),
    ("inicio", ""),
];

const FILE_EXTS: &[&str] = &[
    ".txt", ".md", ".pdf", ".doc", ".docx", ".xls", ".xlsx", ".csv", ".json", ".toml", ".yaml",
    ".yml", ".xml", ".png", ".jpg", ".jpeg", ".gif", ".mp4", ".mp3", ".zip", ".exe", ".msi", ".bat",
    ".cmd", ".ps1", ".vbs", ".js", ".py", ".rs",
];

fn has_unsafe_chars(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_control()
            || matches!(c, '|' | '&' | ';' | '<' | '>' | '`' | '$' | '"' | '\'' | '\0')
    })
}

fn looks_like_bare_host(s: &str) -> bool {
    if s.contains(' ') || s.contains('@') || s.contains('\\') || s.starts_with('.') || s.ends_with('.') {
        return false;
    }
    let low = s.to_ascii_lowercase();
    if FILE_EXTS.iter().any(|ext| low.ends_with(ext)) {
        return false;
    }
    let host = low.split('/').next().unwrap_or("");
    let host = host.split(':').next().unwrap_or("");
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() < 2 {
        return false;
    }
    let tld = parts.last().copied().unwrap_or("");
    tld.len() >= 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && parts.iter().all(|p| {
            !p.is_empty()
                && !p.starts_with('-')
                && !p.ends_with('-')
                && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Resolve `raw` into a safe `OpenKind` for Windows `ShellExecuteW`.
pub fn resolve(raw: &str, home: Option<&Path>) -> Result<OpenKind, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 200 || has_unsafe_chars(trimmed) {
        return Err("bad_command: invalid open target".into());
    }
    let low = trimmed.to_lowercase();

    // 1. Known built-in Windows apps (takes precedence over bare-host matching e.g. draw.io).
    if let Some((_, target)) = KNOWN_APPS.iter().find(|(k, _)| *k == low) {
        return Ok(OpenKind::App((*target).into()));
    }

    // 2. Explicit URL scheme: allow ONLY http:// and https:// with no embedded credentials.
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let scheme_low = scheme.to_ascii_lowercase();
        if scheme_low != "http" && scheme_low != "https" {
            return Err(format!("bad_command: unsupported URL scheme {scheme_low}:"));
        }
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() || authority.contains('@') || trimmed.contains(' ') {
            return Err("bad_command: malformed or credentialed URL".into());
        }
        return Ok(OpenKind::Url(trimmed.to_string()));
    }

    // Refuse other colon schemes such as file:, javascript:, ms-msdt:, cmd:
    if let Some((prefix, _)) = trimmed.split_once(':') {
        let is_drive = prefix.len() == 1 && prefix.bytes().all(|b| b.is_ascii_alphabetic());
        if !is_drive {
            return Err(format!("bad_command: unsupported scheme {prefix}:"));
        }
    }

    // 3. Known user folders (Downloads, Documents, Desktop, ... or ~/Subfolder).
    if let Some((_, sub)) = KNOWN_FOLDERS.iter().find(|(k, _)| *k == low) {
        let base = home.ok_or("no user profile directory")?;
        return Ok(OpenKind::Folder(if sub.is_empty() { base.to_path_buf() } else { base.join(sub) }));
    }
    if let Some(rel) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        let base = home.ok_or("no user profile directory")?;
        if rel.is_empty() || rel.contains("..") {
            return Err("bad_command: invalid home subpath".into());
        }
        return Ok(OpenKind::Folder(base.join(rel)));
    }

    // 4. Bare web hosts like "gmail.com" or "github.com/creachec/freefall".
    if looks_like_bare_host(trimmed) {
        return Ok(OpenKind::Url(format!("https://{trimmed}")));
    }

    // 5. Plain app executable name (letters, digits, spaces, '.', '-', '_').
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") {
        return Err("bad_command: arbitrary paths are not allowed in open".into());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '.' | '-' | '_'))
    {
        return Err("bad_command: unsupported characters in app name".into());
    }
    let exe = if low.ends_with(".exe") {
        trimmed.to_string()
    } else if !trimmed.contains(' ') && !trimmed.contains('.') {
        format!("{trimmed}.exe")
    } else {
        trimmed.to_string()
    };
    Ok(OpenKind::App(exe))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_known_apps_folders_and_safe_urls() {
        let home = Path::new(r"C:\Users\demo");
        assert_eq!(resolve("Notepad", Some(home)).unwrap(), OpenKind::App("notepad.exe".into()));
        assert_eq!(resolve("Google Chrome", Some(home)).unwrap(), OpenKind::App("chrome.exe".into()));
        assert_eq!(resolve("Settings", Some(home)).unwrap(), OpenKind::App("ms-settings:".into()));
        assert_eq!(
            resolve("Downloads", Some(home)).unwrap(),
            OpenKind::Folder(PathBuf::from(r"C:\Users\demo\Downloads"))
        );
        assert_eq!(
            resolve("~/Projects", Some(home)).unwrap(),
            OpenKind::Folder(PathBuf::from(r"C:\Users\demo\Projects"))
        );
        assert_eq!(
            resolve("https://github.com/creachec/freefall", Some(home)).unwrap(),
            OpenKind::Url("https://github.com/creachec/freefall".into())
        );
        assert_eq!(
            resolve("gmail.com", Some(home)).unwrap(),
            OpenKind::Url("https://gmail.com".into())
        );
    }

    #[test]
    fn resolves_portuguese_apps_and_folders_with_or_without_accents() {
        let home = Path::new(r"C:\Users\demo");
        assert_eq!(resolve("Bloco de Notas", Some(home)).unwrap(), OpenKind::App("notepad.exe".into()));
        assert_eq!(resolve("Notas", Some(home)).unwrap(), OpenKind::App("notepad.exe".into()));
        assert_eq!(resolve("Calculadora", Some(home)).unwrap(), OpenKind::App("calc.exe".into()));
        assert_eq!(resolve("Navegador", Some(home)).unwrap(), OpenKind::App("chrome.exe".into()));
        assert_eq!(resolve("Configurações", Some(home)).unwrap(), OpenKind::App("ms-settings:".into()));
        assert_eq!(resolve("configuracoes", Some(home)).unwrap(), OpenKind::App("ms-settings:".into()));
        assert_eq!(resolve("Explorador de Arquivos", Some(home)).unwrap(), OpenKind::App("explorer.exe".into()));
        assert_eq!(resolve("Gerenciador de Tarefas", Some(home)).unwrap(), OpenKind::App("taskmgr.exe".into()));
        assert_eq!(resolve("Captura de Tela", Some(home)).unwrap(), OpenKind::App("snippingtool.exe".into()));
        assert_eq!(resolve("PowerShell", Some(home)).unwrap(), OpenKind::App("wt.exe".into()));

        assert_eq!(
            resolve("Área de Trabalho", Some(home)).unwrap(),
            OpenKind::Folder(PathBuf::from(r"C:\Users\demo\Desktop"))
        );
        assert_eq!(
            resolve("area de trabalho", Some(home)).unwrap(),
            OpenKind::Folder(PathBuf::from(r"C:\Users\demo\Desktop"))
        );
        assert_eq!(
            resolve("Documentos", Some(home)).unwrap(),
            OpenKind::Folder(PathBuf::from(r"C:\Users\demo\Documents"))
        );
        assert_eq!(
            resolve("Fotos", Some(home)).unwrap(),
            OpenKind::Folder(PathBuf::from(r"C:\Users\demo\Pictures"))
        );
        assert_eq!(
            resolve("Músicas", Some(home)).unwrap(),
            OpenKind::Folder(PathBuf::from(r"C:\Users\demo\Music"))
        );
        assert_eq!(
            resolve("Vídeos", Some(home)).unwrap(),
            OpenKind::Folder(PathBuf::from(r"C:\Users\demo\Videos"))
        );
        assert_eq!(
            resolve("Pasta Pessoal", Some(home)).unwrap(),
            OpenKind::Folder(PathBuf::from(r"C:\Users\demo"))
        );
        assert_eq!(
            resolve("Início", Some(home)).unwrap(),
            OpenKind::Folder(PathBuf::from(r"C:\Users\demo"))
        );
    }

    #[test]
    fn rejects_dangerous_schemes_credentials_and_injection() {
        let home = Path::new(r"C:\Users\demo");
        for bad in [
            "",
            "javascript:alert(1)",
            "file:///C:/Windows/System32/cmd.exe",
            "ms-msdt:/id",
            "https://user:pass@example.com",
            "notepad.exe & calc.exe",
            "~/../Windows",
            r"C:\Windows\System32\cmd.exe",
            "readme.txt",
        ] {
            if bad == "readme.txt" {
                // Plain file name must NOT become https://readme.txt
                assert!(!matches!(resolve(bad, Some(home)), Ok(OpenKind::Url(_))), "{bad}");
            } else {
                assert!(resolve(bad, Some(home)).is_err(), "{bad}");
            }
        }
    }
}
