//! Site authentication on the site's own machine. Setup saves the policy, and the operator can
//! create or reset the administrator with the site stopped.
//!
//! Passwords come from a hidden prompt or from standard input, never from an argument. The access
//! store is written under the exclusive site lock, so a running site is never changed.

use std::{io::BufRead, path::Path};

use anyhow::{Context, bail};
use clap::Args;
use dotcore::{AccessStoreError, StoppedSiteAccess};
use dotcore_domain::deployment::secret::SecretValue;
use dotcore_site::initial::input_store::{LockedManagerSite, SiteInputLockError};

use super::InitialSiteConfigurationArgs;
use crate::{
    output::{LazyTerminal, OutputFormat, write_yaml},
    terminal::{
        ConfirmPrompt, InputPrompt, Message, Terminal, TerminalCondition,
        controlling_terminal_condition, notify_stderr,
    },
};

/// The command that creates the administrator or sets a new password.
const SET_COMMAND: &str = "dotc site administrator";

/// The username offered when the site has no administrator yet.
const DEFAULT_USERNAME: &str = "admin";

/// Where the administrator's name and password come from.
#[derive(Clone, Debug, Default, Args)]
pub struct AdministratorArgs {
    /// Username of the site's administrator; defaults to the current one, else `admin`.
    #[arg(
        id = "administrator_name",
        long = "administrator-name",
        value_name = "USERNAME"
    )]
    pub name: Option<String>,

    /// Read the administrator's password from one line of standard input instead of asking.
    #[arg(
        id = "administrator_password_stdin",
        long = "administrator-password-stdin"
    )]
    pub password_stdin: bool,
}

/// Sets a new password for the site's administrator, creating the administrator when the site has
/// none. The site must be stopped.
#[derive(Debug, Args)]
pub struct SiteAdministratorArgs {
    #[command(flatten)]
    pub administrator: AdministratorArgs,
}

/// How setup configures site authentication.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum AdministratorPlan {
    /// Saves the operator's choice to run without authentication.
    DisableAuthentication,

    /// Reads the password from standard input.
    Stdin { name: Option<String> },

    /// Asks on the terminal.
    Ask { name: Option<String> },
}

impl AdministratorPlan {
    pub(super) fn protection_requested(arguments: &InitialSiteConfigurationArgs) -> bool {
        arguments.auth
            || arguments.administrator.name.is_some()
            || arguments.administrator.password_stdin
    }

    /// Resolves setup intent. Protected setup needs a usable password source.
    pub(super) fn from_arguments(
        arguments: &InitialSiteConfigurationArgs,
        yaml: bool,
    ) -> Option<Self> {
        let name = arguments.administrator.name.clone();
        if arguments.administrator.password_stdin {
            Some(Self::Stdin { name })
        } else if !Self::protection_requested(arguments) {
            Some(Self::DisableAuthentication)
        } else if can_ask(arguments, yaml) {
            Some(Self::Ask { name })
        } else {
            None
        }
    }
}

pub(super) const OPEN_WARNING: &str = "Authentication will be off for a new site. \
    Anyone who can reach it can manage it and use its models. \
    Use --auth during setup or run dotc site administrator with the site stopped.";

pub(super) fn warn_retained_access() {
    let warning = "Existing authentication settings were kept. Setup ignored the access options. To enable authentication or change the password, stop the site and run dotc site administrator.";
    notify_stderr(
        &[Message::Warning(warning.to_owned())],
        &format!("Warning: {warning}"),
    );
}

pub(super) fn warn_open() {
    notify_stderr(
        &[Message::Warning(OPEN_WARNING.to_owned())],
        &format!("Warning: {OPEN_WARNING}"),
    );
}
/// What setup did to the administrator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SetupOutcome {
    AuthenticationDisabled,

    Created,
}

/// Records the authentication choice only for a new, unconfigured site.
fn setup(
    mut access: StoppedSiteAccess,
    site_dir: &Path,
    plan: &AdministratorPlan,
    terminal: &mut dyn Terminal,
    input: &mut dyn BufRead,
) -> anyhow::Result<SetupOutcome> {
    if access.has_administrator() || access.authentication_disabled() {
        bail!("the site already has an authentication policy");
    }
    let (name, stdin) = match plan {
        AdministratorPlan::DisableAuthentication => {
            access
                .disable_authentication()
                .map_err(|error| access_failure(error, site_dir))?;
            return Ok(SetupOutcome::AuthenticationDisabled);
        }
        AdministratorPlan::Stdin { name } => (name.as_deref(), true),
        AdministratorPlan::Ask { name } => (name.as_deref(), false),
    };
    set_password(&mut access, site_dir, name, stdin, terminal, input)?;
    Ok(SetupOutcome::Created)
}

/// Saves authentication setup after creating the site. On failure, names how to set up
/// the administrator before starting it.
pub(super) fn setup_after_write(
    site: LockedManagerSite,
    plan: &AdministratorPlan,
) -> anyhow::Result<()> {
    let site_dir = site.root().to_owned();
    let access =
        StoppedSiteAccess::open_locked(site).map_err(|error| access_failure(error, &site_dir))?;
    setup(
        access,
        &site_dir,
        plan,
        &mut LazyTerminal::new(),
        &mut std::io::stdin().lock(),
    )
    .map(|_| ())
    .with_context(|| {
        format!("could not set up site authentication; set the administrator with {SET_COMMAND}")
    })
}

/// How to handle an existing site during conditional setup.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum ExistingAccess {
    Keep,
    OfferChoice,
    RequestOpen,
    RequireAuth,
}

/// Offers local setup when the site has no saved access choice. Existing policies stay intact.
pub(super) fn offer(
    site_dir: &Path,
    can_ask: bool,
    intent: ExistingAccess,
    verbose: bool,
    terminal: &mut dyn Terminal,
    input: &mut dyn BufRead,
) -> anyhow::Result<()> {
    let mut access = match StoppedSiteAccess::open(site_dir) {
        Ok(access) => access,
        Err(error)
            if intent == ExistingAccess::RequireAuth || intent == ExistingAccess::RequestOpen =>
        {
            return Err(access_failure(error, site_dir));
        }
        Err(AccessStoreError::SiteRunning) => return Ok(()),
        Err(error) => {
            let error = access_failure(error, site_dir);
            let warning = if verbose {
                format!("{error:#}")
            } else {
                error.to_string()
            };
            let plain = format!("Warning: {warning}");
            notify_stderr(&[Message::Warning(warning)], &plain);
            return Ok(());
        }
    };
    if intent == ExistingAccess::RequireAuth && access.authentication_disabled() {
        bail!("this site is open; run {SET_COMMAND} with the site stopped to enable sign-in");
    }
    if access.authentication_disabled() || access.has_administrator() {
        if intent == ExistingAccess::RequestOpen && access.has_administrator() {
            warn_retained_access();
        }
        return Ok(());
    }

    let open = if intent == ExistingAccess::OfferChoice && can_ask {
        terminal.prompt_context(&Message::Warning(
            "No sign-in settings found. Anyone who can reach an open site can manage it and use its models.".to_owned(),
        ))?;
        terminal.confirm(&ConfirmPrompt::new("Start without authentication?", true))?
    } else {
        intent == ExistingAccess::RequestOpen
    };
    if open {
        return access
            .disable_authentication()
            .map_err(|error| access_failure(error, site_dir));
    }

    let create = can_ask
        && terminal.confirm(&ConfirmPrompt::new(
            "This site has no administrator. Create one now?",
            true,
        ))?;
    if create {
        return set_password(&mut access, site_dir, None, false, terminal, input);
    }
    notify_stderr(
        &[
            Message::Warning("The site cannot start without an administrator".to_owned()),
            Message::Info("Create one on this machine, with the site stopped:".to_owned()),
            Message::Command(SET_COMMAND.to_owned()),
        ],
        &format!(
            "Warning: the site cannot start without an administrator; create one on this machine with the site stopped: {SET_COMMAND}"
        ),
    );
    Ok(())
}

/// Sets the administrator's password on the stopped site, creating the administrator when
/// there is none.
pub(super) fn administer(
    arguments: &SiteAdministratorArgs,
    site_dir: &Path,
    format: OutputFormat,
    terminal: &mut dyn Terminal,
    input: &mut dyn BufRead,
) -> anyhow::Result<()> {
    let administrator = &arguments.administrator;
    if !administrator.password_stdin
        && (format == OutputFormat::Yaml
            || terminal.condition() == TerminalCondition::NonInteractive)
    {
        bail!(
            "setting the password needs a terminal to ask on; run in a terminal or pass --administrator-password-stdin"
        );
    }
    let mut access =
        StoppedSiteAccess::open_for_administration(site_dir, dotcore::composition::site_rules())
            .map_err(|error| access_failure(error, site_dir))?;
    if access.requires_recovery() {
        let warning = "Recreating the administrator will revoke all user API keys. Create new keys for your scripts.";
        notify_stderr(
            &[Message::Warning(warning.to_owned())],
            &format!("Warning: {warning}"),
        );
    }
    let existed = access.has_administrator();
    set_password(
        &mut access,
        site_dir,
        administrator.name.as_deref(),
        administrator.password_stdin,
        terminal,
        input,
    )?;
    if format == OutputFormat::Yaml {
        return write_yaml(&AdministratorDocument {
            site_dir: site_dir.display().to_string(),
            administrator: if existed { "passwordSet" } else { "created" },
        });
    }
    Ok(())
}

/// The result of creating an administrator or setting a password.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct AdministratorDocument {
    site_dir: String,
    administrator: &'static str,
}

/// Whether setup can ask on a controlling terminal. Structured output and unattended setup
/// never prompt.
pub(super) fn can_ask(arguments: &InitialSiteConfigurationArgs, yaml: bool) -> bool {
    !yaml
        && !arguments.non_interactive
        && controlling_terminal_condition() == TerminalCondition::Interactive
}

/// Sets the administrator's password from standard input or by asking, and reports it.
fn set_password(
    access: &mut StoppedSiteAccess,
    site_dir: &Path,
    name: Option<&str>,
    stdin: bool,
    terminal: &mut dyn Terminal,
    input: &mut dyn BufRead,
) -> anyhow::Result<()> {
    let username = name
        .or(access.administrator_username())
        .unwrap_or(DEFAULT_USERNAME)
        .to_owned();
    if stdin {
        let password = read_password(input)?;
        access
            .set_administrator(&username, &password)
            .map_err(|error| access_failure(error, site_dir))?;
    } else {
        ask_and_set(access, site_dir, username, name.is_some(), terminal)?;
    }
    notify_stderr(
        &[Message::Success(
            "Administrator saved; every session ended".to_owned(),
        )],
        "Administrator saved; every session ended",
    );
    Ok(())
}

/// Asks for the username, unless it was named, and a repeated hidden password until the core
/// accepts them.
fn ask_and_set(
    access: &mut StoppedSiteAccess,
    site_dir: &Path,
    default_username: String,
    username_named: bool,
    terminal: &mut dyn Terminal,
) -> anyhow::Result<()> {
    let ask_username = |terminal: &mut dyn Terminal| {
        terminal.input(
            &InputPrompt::new("Administrator username").with_default(default_username.clone()),
        )
    };
    let mut username = if username_named {
        default_username.clone()
    } else {
        ask_username(terminal)?
    };
    loop {
        let password = terminal.secret(
            &InputPrompt::new("Administrator password (at least 5 characters)")
                .with_masked_typing(),
        )?;
        if password
            != terminal.secret(&InputPrompt::new("Repeat the password").with_masked_typing())?
        {
            terminal.prompt_context(&Message::Warning("The passwords differ".to_owned()))?;
            continue;
        }
        match access.set_administrator(&username, &SecretValue::new(password)) {
            Ok(()) => return Ok(()),
            Err(error @ AccessStoreError::InvalidPassword) => {
                terminal.prompt_context(&Message::Warning(error.to_string()))?;
            }
            Err(error @ AccessStoreError::InvalidUsername) if !username_named => {
                terminal.prompt_context(&Message::Warning(error.to_string()))?;
                username = ask_username(terminal)?;
            }
            Err(error) => return Err(access_failure(error, site_dir)),
        }
    }
}

/// Reads the password from one line of `input`, keeping every character but the line ending.
fn read_password(input: &mut dyn BufRead) -> anyhow::Result<SecretValue> {
    let mut line = String::new();
    input
        .read_line(&mut line)
        .context("read the administrator password from standard input")?;
    let password = line.trim_end_matches(['\n', '\r']);
    if password.is_empty() {
        bail!("expected the administrator password on one line of standard input");
    }
    Ok(SecretValue::new(password))
}

/// Explains an access store failure, with the way out when the store can't be used.
fn access_failure(error: AccessStoreError, site_dir: &Path) -> anyhow::Error {
    let context = match &error {
        AccessStoreError::SiteRunning => format!(
            "the site at {} is running; stop it first, then run {SET_COMMAND}",
            site_dir.display()
        ),
        AccessStoreError::Lock(SiteInputLockError::LinkedRoot { path }) => format!(
            "use the real site directory, not a symbolic link: {}",
            path.display()
        ),
        AccessStoreError::Lock(SiteInputLockError::NotManagerSite { path, .. }) => format!(
            "{} is not a manager site; use the site directory on the manager machine",
            path.display()
        ),
        AccessStoreError::Damaged { path, .. }
        | AccessStoreError::InvalidAdministrator { path } => format!(
            "{} is damaged; run {SET_COMMAND} on this machine with the site stopped to repair the account",
            path.display()
        ),
        AccessStoreError::AdministratorMissing => format!(
            "the administrator is missing; run {SET_COMMAND} on this machine with the site stopped"
        ),
        AccessStoreError::RecoveryKeys(_) | AccessStoreError::RecoverySync(_) => format!(
            "could not confirm API key revocation; keep the site stopped and retry {SET_COMMAND}"
        ),
        AccessStoreError::NotOwnerOnly { path } => format!(
            "{} must be readable by its owner only; only the site's owner can administer it, on its machine",
            path.display()
        ),
        _ => format!("the site's access store at {} failed", site_dir.display()),
    };
    anyhow::Error::new(error).context(context)
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Cursor, os::unix::fs::PermissionsExt};

    use dotcore::StoppedSiteAccess;
    use dotcore_domain::deployment::secret::SecretValue;

    use super::{AdministratorPlan, ExistingAccess, SetupOutcome, offer};
    use crate::{
        site::test_support::SiteRoot,
        terminal::{ScriptedAnswer, ScriptedPrompt, ScriptedTerminal, TerminalCondition},
    };

    const PASSWORD: &str = "correct horse battery";

    #[test]
    fn guided_setup_retries_mismatched_and_short_passwords_then_accepts_five_characters() {
        let site = manager_site();
        let mut answered = vec![ScriptedAnswer::Input("owner".to_owned())];
        answered.extend(answers(&[
            PASSWORD, "other", "four", "four", "short", "short",
        ]));
        let mut terminal = ScriptedTerminal::interactive(answered);

        let outcome = setup(
            &site.root,
            &AdministratorPlan::Ask { name: None },
            &mut terminal,
            &mut Cursor::new(Vec::new()),
        )
        .expect("setup");

        assert_eq!(outcome, SetupOutcome::Created);
        assert_eq!(terminal.remaining_answers(), 0);
        assert_eq!(administrator_of(&site), (true, Some("owner".to_owned())));
        let ScriptedPrompt::Input(prompt) = &terminal.prompts()[0] else {
            panic!("username first: {:?}", terminal.prompts())
        };
        assert_eq!(prompt.default(), Some("admin"));
    }

    #[test]
    fn guided_setup_cancelled_leaves_no_administrator() {
        let site = manager_site();
        let mut terminal = ScriptedTerminal::interactive([
            ScriptedAnswer::Input(String::new()),
            ScriptedAnswer::Cancelled,
        ]);

        let error = setup(
            &site.root,
            &AdministratorPlan::Ask { name: None },
            &mut terminal,
            &mut Cursor::new(Vec::new()),
        )
        .expect_err("cancelled");

        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
        assert_eq!(administrator_of(&site), (false, None));
    }

    #[test]
    fn scripted_setup_reads_one_line_and_refuses_an_unexpected_administrator() {
        let site = manager_site();
        let mut terminal = ScriptedTerminal::new(TerminalCondition::NonInteractive, []);
        let plan = AdministratorPlan::Stdin {
            name: Some("owner".to_owned()),
        };

        let created = setup(
            &site.root,
            &plan,
            &mut terminal,
            &mut Cursor::new(format!("{PASSWORD}\nignored\n")),
        )
        .expect("created");
        assert_eq!(created, SetupOutcome::Created);

        for choice in [plan, AdministratorPlan::DisableAuthentication] {
            let error = setup(
                &site.root,
                &choice,
                &mut terminal,
                &mut Cursor::new(Vec::new()),
            )
            .expect_err("unexpected account");
            assert_eq!(
                error.to_string(),
                "the site already has an authentication policy"
            );
        }
        assert_eq!(administrator_of(&site), (true, Some("owner".to_owned())));
    }

    #[test]
    fn scripted_setup_refuses_a_blank_or_missing_password_without_an_account() {
        let site = manager_site();
        let mut terminal = ScriptedTerminal::new(TerminalCondition::NonInteractive, []);
        let plan = AdministratorPlan::Stdin { name: None };

        let blank =
            setup(&site.root, &plan, &mut terminal, &mut Cursor::new("\n")).expect_err("blank");
        let missing = setup(
            &site.root,
            &plan,
            &mut terminal,
            &mut Cursor::new(Vec::new()),
        )
        .expect_err("missing");

        assert!(format!("{blank:#}").contains("standard input"), "{blank:#}");
        assert!(
            format!("{missing:#}").contains("standard input"),
            "{missing:#}"
        );
        assert_eq!(administrator_of(&site), (false, None));
    }

    #[test]
    fn opting_out_records_that_authentication_is_disabled() {
        let site = manager_site();
        let mut terminal = ScriptedTerminal::new(TerminalCondition::NonInteractive, []);

        let outcome = setup(
            &site.root,
            &AdministratorPlan::DisableAuthentication,
            &mut terminal,
            &mut Cursor::new(Vec::new()),
        )
        .expect("disable authentication");

        assert_eq!(outcome, SetupOutcome::AuthenticationDisabled);
        let access = StoppedSiteAccess::open(&site.root).expect("reopen");
        assert!(access.authentication_disabled());
        assert!(!access.has_administrator());
    }

    #[test]
    fn a_running_site_says_to_stop_it_and_is_left_unchanged() {
        let site = manager_site();
        let running = StoppedSiteAccess::open(&site.root).expect("lock held like a running site");
        let mut terminal = ScriptedTerminal::new(TerminalCondition::NonInteractive, []);

        let error = setup(
            &site.root,
            &AdministratorPlan::Stdin { name: None },
            &mut terminal,
            &mut Cursor::new(format!("{PASSWORD}\n")),
        )
        .expect_err("running");

        assert!(
            format!("{error:#}").contains("is running; stop it first"),
            "{error:#}"
        );
        assert!(!running.has_administrator());
        drop(running);
        assert_eq!(administrator_of(&site), (false, None));
    }

    #[test]
    fn a_new_password_on_a_stopped_site_keeps_the_username() {
        let site = manager_site();
        let mut access = StoppedSiteAccess::open(&site.root).expect("open");
        access
            .set_administrator("owner", &SecretValue::new(PASSWORD))
            .expect("create");
        drop(access);
        let mut answered = vec![ScriptedAnswer::Input(String::new())];
        answered.extend(answers(&["another long password", "another long password"]));
        let mut terminal = ScriptedTerminal::interactive(answered);

        super::administer(
            &super::SiteAdministratorArgs {
                administrator: super::AdministratorArgs {
                    name: None,
                    password_stdin: false,
                },
            },
            &site.root,
            crate::output::OutputFormat::Human,
            &mut terminal,
            &mut Cursor::new(Vec::new()),
        )
        .expect("new password");

        assert_eq!(administrator_of(&site), (true, Some("owner".to_owned())));
    }

    #[test]
    fn setup_refuses_a_damaged_store_and_names_explicit_repair() {
        let site = manager_site();
        drop(StoppedSiteAccess::open(&site.root).expect("creates the access folder"));
        let users = site.root.join("access").join("users.json");
        fs::write(&users, "{ not json").expect("damage");
        fs::set_permissions(&users, fs::Permissions::from_mode(0o600)).expect("mode");
        let mut terminal = ScriptedTerminal::new(TerminalCondition::NonInteractive, []);

        let error = setup(
            &site.root,
            &AdministratorPlan::Stdin { name: None },
            &mut terminal,
            &mut Cursor::new(format!("{PASSWORD}\n")),
        )
        .expect_err("damaged");

        let text = format!("{error:#}");
        assert!(text.contains(&users.display().to_string()), "{text}");
        assert!(text.contains("dotc site administrator"), "{text}");
        assert_eq!(fs::read(&users).expect("untouched"), b"{ not json");
    }

    #[test]
    fn an_existing_site_without_one_is_offered_a_terminal_setup_or_told_the_command() {
        let asked = manager_site();
        let mut answered = vec![
            ScriptedAnswer::Confirm(true),
            ScriptedAnswer::Input(String::new()),
        ];
        answered.extend(answers(&[PASSWORD, PASSWORD]));
        let mut terminal = ScriptedTerminal::interactive(answered);
        offer(
            &asked.root,
            true,
            ExistingAccess::Keep,
            false,
            &mut terminal,
            &mut Cursor::new(Vec::new()),
        )
        .expect("offer");
        assert_eq!(administrator_of(&asked), (true, Some("admin".to_owned())));

        let declined = manager_site();
        let mut terminal = ScriptedTerminal::interactive([ScriptedAnswer::Confirm(false)]);
        offer(
            &declined.root,
            true,
            ExistingAccess::Keep,
            false,
            &mut terminal,
            &mut Cursor::new(Vec::new()),
        )
        .expect("offer");
        assert_eq!(administrator_of(&declined), (false, None));

        let unattended = manager_site();
        let mut terminal = ScriptedTerminal::new(TerminalCondition::NonInteractive, []);
        offer(
            &unattended.root,
            false,
            ExistingAccess::Keep,
            false,
            &mut terminal,
            &mut Cursor::new(Vec::new()),
        )
        .expect("offer");
        assert!(terminal.prompts().is_empty());
        assert_eq!(administrator_of(&unattended), (false, None));
    }

    fn setup(
        site_dir: &std::path::Path,
        plan: &AdministratorPlan,
        terminal: &mut ScriptedTerminal,
        input: &mut dyn std::io::BufRead,
    ) -> anyhow::Result<SetupOutcome> {
        let access = StoppedSiteAccess::open(site_dir)
            .map_err(|error| super::access_failure(error, site_dir))?;
        super::setup(access, site_dir, plan, terminal, input)
    }

    fn manager_site() -> SiteRoot {
        let site = SiteRoot::new();
        fs::write(
            site.root.join("site.yaml"),
            "siteId: fixture-site\nnodes:\n- nodeId: fixture-manager\n  siteManager: {}\n",
        )
        .expect("site declaration");
        fs::write(site.root.join("node.yaml"), "nodeId: fixture-manager\n")
            .expect("local node binding");
        site
    }

    fn answers(items: &[&str]) -> Vec<ScriptedAnswer> {
        items
            .iter()
            .map(|item| ScriptedAnswer::Secret((*item).to_owned()))
            .collect()
    }

    fn administrator_of(site: &SiteRoot) -> (bool, Option<String>) {
        let access = StoppedSiteAccess::open(&site.root).expect("open");
        (
            access.has_administrator(),
            access.administrator_username().map(str::to_owned),
        )
    }
}
