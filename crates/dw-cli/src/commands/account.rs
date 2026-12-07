use crate::config::{self, Config, Credentials};
use crate::output::OutputFormat;

/// Validate an account name: must be non-empty after trimming.
fn validate_name(name: &str) -> anyhow::Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Account name cannot be empty.");
    }
    Ok(trimmed.to_string())
}

/// Quote a name for display in shell command suggestions.
fn shell_quote(name: &str) -> String {
    if name.contains(' ') || name.contains('"') || name.contains('\\') || name.contains('\'') {
        // Use single quotes and escape any embedded single quotes
        format!("'{}'", name.replace('\'', "'\\''"))
    } else {
        name.to_string()
    }
}

/// Resolve an account name to its stored key, handling ambiguity.
/// Tries exact key match first, then display name. Errors if multiple display name matches.
fn resolve_name(name: &str, credentials: &Credentials) -> anyhow::Result<String> {
    // Exact key match (case-insensitive)
    if let Some(key) = credentials
        .accounts
        .keys()
        .find(|k| k.eq_ignore_ascii_case(name))
    {
        return Ok(key.clone());
    }

    // Display name match — detect ambiguity
    let matches: Vec<_> = credentials
        .accounts
        .iter()
        .filter(|(k, a)| a.effective_display(k).eq_ignore_ascii_case(name))
        .map(|(k, _)| k.clone())
        .collect();

    match matches.len() {
        1 => Ok(matches.into_iter().next().unwrap()),
        n if n > 1 => anyhow::bail!(
            "Multiple accounts match '{}'. Use the exact key:\n  {}",
            name,
            matches
                .iter()
                .map(|k| format!("dw account switch {}", shell_quote(k)))
                .collect::<Vec<_>>()
                .join("\n  ")
        ),
        _ => anyhow::bail!(
            "Account '{}' not found. Run `dw account list` to see available accounts.",
            name
        ),
    }
}

pub fn list(config: &Config, credentials: &Credentials, _format: OutputFormat) {
    if credentials.accounts.is_empty() {
        eprintln!("No accounts stored. Run `dw login` to authenticate.");
        return;
    }

    let active = config.active_account.as_deref().unwrap_or("");

    for (name, account) in &credentials.accounts {
        let marker = if name == active { "*" } else { " " };
        println!(
            " {} {} (type: {}, email: {})",
            marker, name, account.account_type, account.email
        );
    }

    if credentials.accounts.len() > 1 {
        let names: Vec<_> = credentials
            .accounts
            .keys()
            .map(|k| shell_quote(k))
            .collect();
        eprintln!("\nSwitch with: dw account switch <name>");
        eprintln!("Available: {}", names.join(", "));
    }
}

pub fn switch(name: &str, config: &mut Config) -> anyhow::Result<()> {
    let key = Credentials::update_locked(|fresh| resolve_name(name, fresh))?;
    config.active_account = Some(key.clone());
    config::save_config(config)?;
    eprintln!("Switched to account: {}", key);
    Ok(())
}

pub fn rename(current: &str, new: &str, config: &mut Config) -> anyhow::Result<()> {
    let new = validate_name(new)?;
    let key = Credentials::update_locked(|fresh| {
        let key = resolve_name(current, fresh)?;

        // Case-insensitive uniqueness check (allow case-only rename of the same account)
        if fresh
            .accounts
            .keys()
            .any(|k| k.eq_ignore_ascii_case(&new) && !k.eq_ignore_ascii_case(&key))
        {
            anyhow::bail!("Account '{}' already exists.", new);
        }

        let account = fresh.accounts.remove(&key).ok_or_else(|| {
            anyhow::anyhow!("Account '{}' disappeared while renaming it.", current)
        })?;
        fresh.accounts.insert(new.clone(), account);
        Ok(key)
    })?;

    if config.active_account.as_deref() == Some(&*key) {
        config.active_account = Some(new.clone());
    }
    config::save_config(config)?;
    eprintln!("Renamed '{}' → '{}'", key, new);
    Ok(())
}

pub fn remove(name: &str, config: &mut Config) -> anyhow::Result<()> {
    let (key, next_active) = Credentials::update_locked(|fresh| {
        let key = resolve_name(name, fresh)?;
        fresh.accounts.remove(&key);
        let next_active = if config.active_account.as_deref() == Some(key.as_str()) {
            fresh.accounts.keys().next().cloned()
        } else {
            config.active_account.clone()
        };
        Ok((key, next_active))
    })?;

    config.active_account = next_active;
    config::save_config(config)?;
    eprintln!("Removed account: {}", key);
    Ok(())
}

pub fn current(config: &Config, credentials: &Credentials) {
    match config.active_account.as_deref() {
        Some(name) => {
            if let Some(account) = credentials.accounts.get(name) {
                println!(
                    "{} (type: {}, email: {})",
                    name, account.account_type, account.email
                );
            } else {
                println!("{} (not found in credentials)", name);
            }
        }
        None => {
            eprintln!("No active account. Run `dw login` to authenticate.");
        }
    }
}
