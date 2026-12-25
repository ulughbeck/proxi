//! Interactive menus for `proxi login` and `proxi logout`. Menus appear inline,
//! each replacing the previous one. Esc goes back one menu; Ctrl-C stops.

use std::fmt;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use inquire::ui::RenderConfig;
use inquire::validator::Validation;
use inquire::{Confirm, InquireError, Password, PasswordDisplayMode, Select, Text};
use proxi::accounts::{Accounts, ConfigUpdate, matching_providers};
use proxi::auth::{AccountRecord, Store, native};
use proxi::{Provider, Registry};

const CANCEL: &str = "↑↓ to move, enter to select, esc to cancel";
const BACK: &str = "↑↓ to move, enter to select, esc to go back";
const FILTER: &str = "↑↓ to move, enter to select, type to filter, esc to go back";

/// Flags from `proxi login`.
#[derive(Clone, Default)]
pub struct Options {
    pub name: Option<String>,
    pub manual: bool,
    pub device: bool,
}

enum Step<T> {
    Done(T),
    Back,
}

/// Shows one prompt inline, below the command. The finished prompt is erased so the next one takes its place.
/// Esc becomes `Back`; Ctrl-C stops. The title is drawn as the prompt prefix, because inquire puts a space
/// between the prefix and the message.
fn show<T>(
    title: &str,
    prompt: impl FnOnce(RenderConfig<'_>) -> std::result::Result<T, InquireError>,
) -> Result<Step<T>> {
    let theme = theme();
    let config = theme
        .with_prompt_prefix(inquire::ui::Styled::new(title).with_style_sheet(theme.prompt))
        .with_answered_prompt_prefix(inquire::ui::Styled::new(""));
    let result = prompt(config);
    if matches!(result, Ok(_) | Err(InquireError::OperationCanceled | InquireError::OperationInterrupted)) {
        // Prompts end on one answered line; every call site formats the answer as empty.
        eprint!("\x1b[1A\r\x1b[J");
        std::io::stderr().flush()?;
    }
    match result {
        Ok(value) => Ok(Step::Done(value)),
        Err(InquireError::OperationCanceled) => Ok(Step::Back),
        Err(InquireError::OperationInterrupted) => bail!("cancelled"),
        Err(error) => Err(error.into()),
    }
}

fn terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

fn require_terminal() -> Result<()> {
    if !terminal() {
        bail!("interactive menus need a terminal; name the provider or account in the command");
    }
    Ok(())
}

/// Grey text and a white selection, as in lazyagents.
fn theme() -> inquire::ui::RenderConfig<'static> {
    use inquire::ui::Color;
    let mut theme = RenderConfig::default();
    for style in [
        &mut theme.help_message,
        &mut theme.answer,
        &mut theme.highlighted_option_prefix.style,
        &mut theme.unhighlighted_option_prefix.style,
    ] {
        if matches!(style.fg, Some(Color::LightCyan | Color::DarkCyan)) {
            style.fg = Some(Color::AnsiValue(250));
        }
    }
    if let Some(selected) = &mut theme.selected_option {
        selected.fg = Some(Color::AnsiValue(15));
        theme.option.fg = Some(Color::AnsiValue(250));
        for style in [
            &mut theme.highlighted_option_prefix.style,
            &mut theme.scroll_up_prefix.style,
            &mut theme.scroll_down_prefix.style,
        ] {
            style.fg = Some(Color::AnsiValue(15));
        }
    }
    theme
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Account,
    ApiKey,
    Import,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kind::Account => "Sign in with an account",
            Kind::ApiKey => "Sign in with an API key",
            Kind::Import => "Import an existing login",
        })
    }
}

struct Choice {
    provider: Arc<dyn Provider>,
    accounts: usize,
    /// Mark the sign-in kind when both kinds share one list.
    tagged: bool,
}

impl fmt::Display for Choice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.provider.label())?;
        if self.tagged {
            f.write_str(if self.provider.kind() == proxi::providers::Kind::ApiKey {
                " [API key]"
            } else {
                " [account]"
            })?;
        }
        match self.accounts {
            0 => Ok(()),
            1 => f.write_str("  ✓ 1 saved"),
            count => write!(f, "  ✓ {count} saved"),
        }
    }
}

fn pick_provider(registry: &Registry, accounts: &[AccountRecord], kind: Kind) -> Result<Step<Arc<dyn Provider>>> {
    let providers = registry
        .iter()
        .filter(|provider| match kind {
            Kind::Account => provider.oauth().is_some() || provider.device().is_some(),
            Kind::ApiKey => provider.kind() == proxi::providers::Kind::ApiKey,
            Kind::Import => true,
        })
        .cloned()
        .collect();
    choose_provider(accounts, providers, false, FILTER)
}

fn choose_provider(
    accounts: &[AccountRecord],
    providers: Vec<Arc<dyn Provider>>,
    tagged: bool,
    help: &str,
) -> Result<Step<Arc<dyn Provider>>> {
    let mut choices = providers
        .into_iter()
        .map(|provider| Choice {
            accounts: accounts.iter().filter(|account| account.provider == provider.id()).count(),
            provider,
            tagged,
        })
        .collect::<Vec<_>>();
    choices.sort_by_key(|choice| (choice.provider.kind().priority(), choice.provider.label()));
    let step = show("Select a provider:", |config| {
        Select::new("", choices)
            .with_render_config(config)
            .with_formatter(&|_| String::new())
            .with_help_message(help)
            .with_page_size(8)
            .prompt()
    })?;
    Ok(match step {
        Step::Done(choice) => Step::Done(choice.provider),
        Step::Back => Step::Back,
    })
}

/// Finds a provider by ID. An unknown name lists the valid IDs.
pub fn provider(registry: &Registry, name: &str) -> Result<Arc<dyn Provider>> {
    registry.get(name).with_context(|| {
        let ids = registry.iter().map(|provider| provider.id()).collect::<Vec<_>>();
        format!("unknown provider {name}; use one of: {}", ids.join(", "))
    })
}

/// `proxi login [provider]`. Without a provider, a terminal asks how to sign in, then the provider.
pub async fn login(registry: &Registry, accounts: &Accounts, provider: Option<&str>, options: Options) -> Result<()> {
    let store = accounts.store();
    if let Some(name) = &options.name {
        proxi::auth::validate_name(name)?;
    }
    if let Some(provider) = provider {
        let provider = self::provider(registry, provider)?;
        sign_in(provider, accounts, options, None).await?;
        return Ok(());
    }
    require_terminal()?;
    let saved = store.list()?;
    loop {
        let Step::Done(kind) = show("Select authentication method:", |config| {
            Select::new("", vec![Kind::Account, Kind::ApiKey, Kind::Import])
                .with_render_config(config)
                .with_formatter(&|_| String::new())
                .with_help_message(CANCEL)
                .without_filtering()
                .prompt()
        })?
        else {
            return Ok(());
        };
        if kind == Kind::Import {
            if let Step::Done(()) = import_menu(registry, accounts, None, options.name.clone())? {
                return Ok(());
            }
            continue;
        }
        loop {
            let Step::Done(provider) = pick_provider(registry, &saved, kind)? else { break };
            // Esc inside the sign-in returns to the provider list.
            if let Step::Done(()) = sign_in(provider, accounts, options.clone(), Some(kind)).await? {
                return Ok(());
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Method {
    Browser,
    Manual,
    Device,
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Method::Browser => "Browser on this machine",
            Method::Manual => "Paste the redirect URL (browser on another machine)",
            Method::Device => "Device code (sign in on another device)",
        })
    }
}

/// A menu selection also asks for the account name and sign-in method.
async fn sign_in(
    provider: Arc<dyn Provider>,
    accounts: &Accounts,
    options: Options,
    selected: Option<Kind>,
) -> Result<Step<()>> {
    let guided = selected.is_some();
    let key_login = selected == Some(Kind::ApiKey)
        || (selected.is_none()
            && provider.kind() == proxi::providers::Kind::ApiKey
            && (provider.oauth().is_none() || (!terminal() && !options.manual && !options.device)));
    let store = accounts.store();
    let name = match options.name {
        Some(name) => name,
        None if guided => match ask_name(store, provider.id())? {
            Step::Done(name) => name,
            Step::Back => return Ok(Step::Back),
        },
        None => store.available_name(provider.id()),
    };
    if key_login {
        if options.manual || options.device {
            bail!("--manual and --device apply to account sign-in");
        }
        let key = if terminal() {
            let label = format!("{} API key:", provider.label());
            let step = show(&label, |config| {
                Password::new("")
                    .with_render_config(config)
                    .with_formatter(&|_| String::new())
                    .with_display_mode(PasswordDisplayMode::Masked)
                    .without_confirmation()
                    .with_help_message("saved only in the proxi credential store, esc to go back")
                    .with_validator(|key: &str| {
                        Ok(if key.trim().is_empty() {
                            Validation::Invalid("enter a key".into())
                        } else {
                            Validation::Valid
                        })
                    })
                    .prompt()
            })?;
            match step {
                Step::Done(key) => key,
                Step::Back => return Ok(Step::Back),
            }
        } else {
            let mut key = String::new();
            std::io::stdin().read_to_string(&mut key)?;
            if key.trim().is_empty() {
                bail!("pipe the API key on standard input, for example: printf %s \"$KEY\" | proxi login <provider>");
            }
            key
        };
        let credentials = provider.import_credentials(serde_json::json!({ "api_key": key.trim() }))?;
        let change = accounts.save(provider.as_ref(), credentials, Some(&name))?;
        println!("Saved API key: {} ({})", change.account.id, change.account.provider);
        report_config(accounts, &change.config);
        return Ok(Step::Done(()));
    }
    let Some(config) = accounts.sign_in(provider.as_ref(), Some(&name))? else {
        bail!("{} does not support account sign-in", provider.id());
    };
    let method = if options.device {
        Method::Device
    } else if options.manual {
        Method::Manual
    } else if guided {
        let mut methods = vec![Method::Browser, Method::Manual];
        if provider.device().is_some() {
            methods.push(Method::Device);
        }
        let step = show("Select sign-in method:", |config| {
            Select::new("", methods)
                .with_render_config(config)
                .with_formatter(&|_| String::new())
                .with_help_message(BACK)
                .without_filtering()
                .prompt()
        })?;
        match step {
            Step::Done(method) => method,
            Step::Back => return Ok(Step::Back),
        }
    } else {
        Method::Browser
    };
    let client = proxi::transport::client(provider.http_profile())?;
    let credentials = match method {
        Method::Device => super::sign_in::device_login(provider.as_ref(), &client).await?,
        Method::Browser => super::sign_in::login(provider.as_ref(), &config, &client, false).await?,
        Method::Manual => super::sign_in::login(provider.as_ref(), &config, &client, true).await?,
    };
    let change = accounts.save(provider.as_ref(), credentials, Some(&name))?;
    println!("Signed in: {} ({})", change.account.id, change.account.provider);
    report_config(accounts, &change.config);
    Ok(Step::Done(()))
}

fn ask_name(store: &Store, provider: &str) -> Result<Step<String>> {
    let default = store.available_name(provider);
    let store = store.clone();
    show("Account name:", |config| {
        Text::new("")
            .with_render_config(config)
            .with_formatter(&|_| String::new())
            .with_default(&default)
            .with_help_message("letters, numbers, hyphens, or underscores, esc to go back")
            .with_validator(move |name: &str| {
                Ok(if let Err(error) = proxi::auth::validate_name(name) {
                    Validation::Invalid(error.to_string().into())
                } else if store.contains(name) {
                    Validation::Invalid("an account with this name already exists".into())
                } else {
                    Validation::Valid
                })
            })
            .prompt()
    })
}

/// A login to import: a native client's file found on this machine, or a file the user names.
struct Source {
    found: Option<(&'static str, PathBuf, Arc<dyn Provider>)>,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.found {
            Some((client, path, _)) => write!(f, "{client}  {}", path.display()),
            None => f.write_str("Another credential file"),
        }
    }
}

/// The Codex and Claude Code logins on this machine that no saved account holds yet.
fn native_logins(registry: &Registry, store: &Store) -> Vec<Source> {
    [("Codex", native::Format::Codex), ("Claude Code", native::Format::ClaudeCode)]
        .into_iter()
        .filter_map(|(client, format)| {
            let path = format.default_path()?;
            let value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            native::Link::detect(&path, &value)?;
            let [provider] = matching_providers(store, registry.iter(), &path).ok()?.try_into().ok()?;
            Some(Source { found: Some((client, path, provider)) })
        })
        .collect()
}

/// `proxi login --import [file]`. Without a file, a terminal shows the logins found on this machine.
pub fn import(
    registry: &Registry,
    accounts: &Accounts,
    file: Option<PathBuf>,
    provider: Option<&str>,
    name: Option<String>,
) -> Result<()> {
    let store = accounts.store();
    if let Some(name) = &name {
        proxi::auth::validate_name(name)?;
    }
    let provider = provider.map(|provider| self::provider(registry, provider)).transpose()?;
    let Some(file) = file else {
        if !terminal() {
            bail!("the list of logins needs a terminal; give the file, as in `proxi login --import <file>`");
        }
        import_menu(registry, accounts, provider, name)?;
        return Ok(());
    };
    let provider = match provider {
        Some(provider) => provider,
        None => match matching_providers(store, registry.iter(), &file) {
            Err(reason) => bail!("{}: {reason}", file.display()),
            Ok(fits) if fits.len() == 1 => fits[0].clone(),
            Ok(fits) if terminal() => match choose_provider(&store.list()?, fits, true, CANCEL)? {
                Step::Done(provider) => provider,
                Step::Back => return Ok(()),
            },
            Ok(fits) => {
                let ids = fits.iter().map(|provider| provider.id()).collect::<Vec<_>>();
                bail!(
                    "{} fits {}; name the provider, as in `proxi login {} --import <file>`",
                    file.display(),
                    ids.join(" and "),
                    ids[0]
                )
            }
        },
    };
    save_import(accounts, provider.as_ref(), &file, name.as_deref())
}

/// Lets the user pick a login to import, then its account name. `provider` and `name` skip those questions.
fn import_menu(
    registry: &Registry,
    accounts: &Accounts,
    provider: Option<Arc<dyn Provider>>,
    name: Option<String>,
) -> Result<Step<()>> {
    let store = accounts.store();
    let mut sources = native_logins(registry, store);
    sources.retain(|source| {
        provider
            .as_ref()
            .is_none_or(|provider| source.found.as_ref().is_some_and(|found| found.2.id() == provider.id()))
    });
    sources.push(Source { found: None });
    loop {
        let Step::Done(source) = show("Select a login to import:", |config| {
            Select::new("", sources.iter().collect())
                .with_render_config(config)
                .with_formatter(&|_| String::new())
                .with_help_message(BACK)
                .without_filtering()
                .prompt()
        })?
        else {
            return Ok(Step::Back);
        };
        let (path, chosen) = match &source.found {
            Some((_, path, found)) => (path.clone(), found.clone()),
            None => {
                let candidates = registry
                    .iter()
                    .filter(|candidate| provider.as_ref().is_none_or(|provider| provider.id() == candidate.id()))
                    .cloned()
                    .collect::<Vec<_>>();
                let validate = (store.clone(), candidates.clone());
                let step = show("Credential file:", |config| {
                    Text::new("")
                        .with_render_config(config)
                        .with_formatter(&|_| String::new())
                        .with_help_message("a path, esc to go back")
                        .with_validator(move |path: &str| {
                            let path = native::expand(path);
                            if !path.is_file() {
                                return Ok(Validation::Invalid("no file at this path".into()));
                            }
                            Ok(match matching_providers(&validate.0, &validate.1, &path) {
                                Err(reason) => Validation::Invalid(reason.to_string().into()),
                                Ok(_) => Validation::Valid,
                            })
                        })
                        .prompt()
                })?;
                let Step::Done(path) = step else { continue };
                let path = native::expand(&path);
                let mut fits = matching_providers(store, &candidates, &path)?;
                let chosen = if fits.len() == 1 {
                    fits.remove(0)
                } else {
                    match choose_provider(&store.list()?, fits, true, BACK)? {
                        Step::Done(provider) => provider,
                        Step::Back => continue,
                    }
                };
                (path, chosen)
            }
        };
        let name = match &name {
            Some(name) => name.clone(),
            None => match ask_name(store, chosen.id())? {
                Step::Done(name) => name,
                Step::Back => continue,
            },
        };
        save_import(accounts, chosen.as_ref(), &path, Some(&name))?;
        return Ok(Step::Done(()));
    }
}

fn save_import(accounts: &Accounts, provider: &dyn Provider, path: &Path, name: Option<&str>) -> Result<()> {
    let change = accounts.import(provider, path, name)?;
    let account = &change.account;
    match &account.shared_with {
        Some(client) => println!("Imported {} ({}), shared with {}", account.id, account.provider, client),
        None => println!("Imported {} ({})", account.id, account.provider),
    }
    report_config(accounts, &change.config);
    Ok(())
}

/// Render settings changes after the account operation has completed.
pub fn report_config(accounts: &Accounts, update: &ConfigUpdate) {
    let path = accounts.config_path();
    for name in &update.added {
        eprintln!("Added [accounts.{name}] to {} with the default settings.", path.display());
    }
    for name in &update.removed {
        eprintln!("Removed [accounts.{name}] from {}.", path.display());
    }
    if let Some(error) = &update.error {
        eprintln!("Could not update the accounts in {}: {error}", path.display());
    }
}

struct Saved {
    record: AccountRecord,
    label: String,
}

impl fmt::Display for Saved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}  {}", self.record.id, self.label)?;
        match &self.record.link {
            Some(link) => write!(f, "  ✓ shared with {}", link.client()),
            None => Ok(()),
        }
    }
}

/// `proxi logout [name]`. Without a name, a terminal shows the saved accounts.
pub fn logout(registry: &Registry, accounts: &Accounts, name: Option<String>) -> Result<()> {
    let store = accounts.store();
    let name = match name {
        Some(name) => {
            let names = store.names()?;
            if !names.contains(&name) {
                bail!("no account named {name}; the accounts are: {}", names.join(", "));
            }
            name
        }
        None => {
            require_terminal()?;
            let accounts = store
                .list()?
                .into_iter()
                .map(|record| {
                    let label = registry.get(&record.provider).map_or_else(
                        || record.provider.clone(),
                        |provider| {
                            let kind =
                                if provider.kind() == proxi::providers::Kind::ApiKey { " [API key]" } else { "" };
                            format!("{}{kind}", provider.label())
                        },
                    );
                    Saved { record, label }
                })
                .collect::<Vec<_>>();
            if accounts.is_empty() {
                println!("No saved accounts.");
                return Ok(());
            }
            let help = "↑↓ to move, enter to select, type to filter, esc to cancel";
            loop {
                let Step::Done(account) = show("Select an account to sign out of:", |config| {
                    Select::new("", accounts.iter().collect())
                        .with_render_config(config)
                        .with_formatter(&|_| String::new())
                        .with_help_message(help)
                        .with_page_size(8)
                        .prompt()
                })?
                else {
                    return Ok(());
                };
                let title = match &account.record.link {
                    Some(link) => format!("Sign out of {}? {} stays signed in.", account.record.id, link.client()),
                    None => format!("Sign out of {}? This deletes its saved credentials.", account.record.id),
                };
                let step = show(&title, |config| {
                    Confirm::new("")
                        .with_render_config(config)
                        .with_formatter(&|_| String::new())
                        .with_default(false)
                        .with_help_message("y to sign out, n or esc to go back")
                        .prompt()
                })?;
                if let Step::Done(true) = step {
                    break account.record.id.clone();
                }
            }
        }
    };
    let update = accounts.remove(&name)?;
    println!("Signed out of {name}");
    report_config(accounts, &update);
    Ok(())
}
