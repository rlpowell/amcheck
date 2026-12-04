#![warn(clippy::all, clippy::pedantic)]
use core::panic;
use secrecy::ExposeSecret;
use std::cmp::Ordering;
use std::collections::HashMap;

use amcheck::configuration::{
    get_configuration, get_environment, Action, CheckerTree, Filter, Handler, MatcherPart,
};

use amcheck::configuration::DateEmpty;
use amcheck::configuration::MatchEmpty;
use amcheck::my_imap_wrapper::{my_uid_search, Uid};

use error_stack::{Result, ResultExt};
use thiserror::Error;

use tracing::{debug, enabled, error, info, trace, warn, Level};
use tracing_subscriber::EnvFilter;

use clap;

#[derive(clap::Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Move matching mails from INBOX to the storage folder
    Move {
        /// Don't actually move anything, just report what would happen
        #[arg(long)]
        noop: bool,
    },
    /// Check all mails in storage against the configured rules
    Check {
        /// Don't actually change anything, just report what would happen
        #[arg(long)]
        noop: bool,
    },
    /// List currently-flagged problems from the last check run
    List,
    /// Show one mail's body from a flagged check (mail_index defaults to 1, newest first)
    Show {
        check_index: std::num::NonZeroUsize,
        #[arg(default_value_t = std::num::NonZeroUsize::new(1).unwrap())]
        mail_index: std::num::NonZeroUsize,
    },
    /// Delete all mails behind a flagged check
    Delete {
        check_index: std::num::NonZeroUsize,
        /// Don't actually delete anything, just report what would happen
        #[arg(long)]
        noop: bool,
    },
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Mail {
    pub uid: Uid,
    pub subject: String,
    pub from_addr: String,
    pub date: time::OffsetDateTime,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct CheckState {
    check_name: String,
    path: String,
    mails: Vec<Mail>,
}

#[derive(Debug, Default)]
struct CheckStates {
    entries: Vec<CheckState>,
    deleted_uids: std::collections::HashSet<Uid>,
}

#[derive(Debug, Error)]
enum MyError {
    #[error("IMAP error")]
    Imap,
    #[error("serde error")]
    Serde,
    #[error("Mail format error: {0}")]
    MailFormat(&'static str),
    #[error("Date formatting error")]
    DateFormatting,
    #[error("Could not subtract {0} days from now.")]
    DateSubtraction(i64),
    #[error("Mail with UID {0} not found; it may have been deleted since, or during, the last 'check' run")]
    MailNotFound(Uid),
}

#[tracing::instrument]
fn main() -> Result<(), MyError> {
    tracing_subscriber::fmt()
        .with_level(true)
        .with_target(true)
        .with_env_filter(EnvFilter::from_default_env())
        .pretty()
        .init();

    let settings = get_configuration().expect("Failed to read configuration.");

    debug!("Settings: {:#?}", settings);

    let cli = <Cli as clap::Parser>::parse();

    // If the command is list, run it here to save us an unnecessary imap connection
    if let Command::List = cli.command {
        return list_state();
    }

    let mut client = imap::ClientBuilder::new(settings.imapserver, 993);
    if get_environment() == amcheck::configuration::Environment::Test {
        // DANGER: do not use in prod!
        client = client.danger_skip_tls_verify(true);
    }
    let client = client.connect().change_context(MyError::Imap)?;

    // The client we have here is unauthenticated;
    // to do anything useful with the e-mails, we need to log in
    let mut imap_session = client
        .login(settings.login, settings.password.expose_secret())
        .expect("Can't authenticate.");

    if enabled!(Level::TRACE) {
        // At trace level, show all communications
        imap_session.debug = true;
    }

    match cli.command {
        Command::Move { noop } => move_to_storage(
            &mut imap_session,
            settings.handlers,
            &settings.inbox_name,
            &settings.storage_folder_name,
            settings.days_back,
            noop,
        )?,
        Command::Check { noop } => check_storage(
            &mut imap_session,
            settings.handlers,
            &settings.storage_folder_name,
            noop,
            settings.gmail_delete_hack,
        )?,
        // List was handled above already
        Command::List => unreachable!(),
        Command::Show {
            check_index,
            mail_index,
        } => show_command(
            &mut imap_session,
            &settings.storage_folder_name,
            check_index,
            mail_index,
        )?,
        Command::Delete { check_index, noop } => delete_command(
            &mut imap_session,
            noop,
            &settings.storage_folder_name,
            check_index,
            settings.gmail_delete_hack,
        )?,
    }

    // Be nice to the server and log out
    imap_session.logout().change_context(MyError::Imap)?;

    Ok(())
}

fn delete_command(
    imap_session: &mut imap::Session<Box<dyn imap::ImapConnection>>,
    noop: bool,
    storage_folder_name: &str,
    check_index: std::num::NonZeroUsize,
    gmail_delete_hack: bool,
) -> Result<(), MyError> {
    let mut states = read_state()?;
    let state = states.get(check_index.get() - 1).unwrap_or_else(|| {
        panic!(
            "No such check: {check_index} (valid range: 1..={})",
            states.len()
        )
    });

    if noop {
        println!(
            "Would delete {} mails for check '{}':",
            state.mails.len(),
            state.check_name
        );
        for mail in &state.mails {
            println!("  {} | {} | {}", mail.date, mail.from_addr, mail.subject);
        }
    } else {
        imap_session
            .select(storage_folder_name)
            .change_context(MyError::Imap)?;

        let uids: Vec<Uid> = state.mails.iter().map(|m| m.uid).collect();
        delete_mails(
            false,
            &state.check_name,
            imap_session,
            &uids,
            gmail_delete_hack,
        )?;

        // We already checked that this subtraction was safe above
        states.remove(check_index.get() - 1);
        write_state(&states)?;
    }

    Ok(())
}

fn show_command(
    imap_session: &mut imap::Session<Box<dyn imap::ImapConnection>>,
    storage_folder_name: &str,
    check_index: std::num::NonZeroUsize,
    mail_index: std::num::NonZeroUsize,
) -> Result<(), MyError> {
    let states = read_state()?;

    let state = states.get(check_index.get() - 1).unwrap_or_else(|| {
        panic!(
            "No such check: {check_index} (valid range: 1..={})",
            states.len()
        )
    });

    let state_mail = state.mails.get(mail_index.get() - 1).unwrap_or_else(|| {
        panic!(
            "No such mail: {mail_index} (valid range: 1..={})",
            state.mails.len()
        )
    });

    imap_session
        .select(storage_folder_name)
        .change_context(MyError::Imap)?;

    let raw_mail = imap_session
        .uid_fetch(state_mail.uid.to_string(), "BODY.PEEK[TEXT]")
        .expect("Couldn't fetch mails!");

    let mail = raw_mail
        .iter()
        .next()
        .ok_or(MyError::MailNotFound(state_mail.uid))?;

    let body = match mail.text() {
        Some(x) => std::str::from_utf8(x)
            .unwrap_or_else(|err| {
                panic!(
                    "Mail body was not valid utf-8\n\nerror is: {err}\n\nfrom_addr: {}, subject: {}, date: {}",
                    state_mail.from_addr,
                    state_mail.subject,
                    state_mail.date
                )
            })
        .to_string(),
        None => {
            // Was not able to trigger this in testing without doing obviously wrong things
            // like not fetching the body at all.
            panic!(
                "Mail has no body\n\nfrom_addr: {}, subject: {}, date: {}",
                state_mail.from_addr,
                state_mail.subject,
                state_mail.date
            )
        }
    };

    println!(
        "\n{}: Bad Check {}\n    final remaining bad email count {}\n    path {}\n\n",
        check_index,
        state.check_name,
        state.mails.len(),
        state.path,
    );
    println!("\n\n");
    println!("Subject: {}", state_mail.subject);
    println!("Date: {}", state_mail.date);
    println!("From: {}", state_mail.from_addr);
    println!("\n\n");
    println!("body: {}", body);

    Ok(())
}

fn list_state() -> Result<(), MyError> {
    let states = read_state()?;
    for (i, state) in states.iter().enumerate() {
        let most_recent: String;
        if state.mails.len() > 0 {
            most_recent = state.mails[0].date.to_string();
        } else {
            most_recent = "NONE".to_string();
        }

        println!(
            "{}: Bad Check {}\n    final remaining bad email count {}\n    path {}\n    most recent email {}\n",
            i + 1,
            state.check_name,
            state.mails.len(),
            state.path,
            most_recent,
        );
    }

    Ok(())
}

#[tracing::instrument]
fn addresses_to_string(addresses: Option<&Vec<imap_proto::Address>>) -> Result<String, MyError> {
    match addresses {
        Some(x) => Ok(x
            .iter()
            .map(address_to_string)
            .collect::<Result<Vec<_>, _>>()?
            .join(", ")),
        None => Err(MyError::MailFormat("No addresses found").into()),
    }
}

#[tracing::instrument]
fn address_to_string(address: &imap_proto::Address) -> Result<String, MyError> {
    let name = match address.name.as_ref() {
        Some(x) => std::str::from_utf8(x).change_context(MyError::MailFormat(
            "Couldn't convert a name in an Address to UTF-8",
        ))?,
        None => "",
    };

    let address_lp = match address.mailbox.as_ref() {
        Some(x) => x,
        // Couldn't get this to trigger in testing
        None => Err(MyError::MailFormat("Address Local Part Missing"))?,
    };

    let localpart = std::str::from_utf8(address_lp)
        .change_context(MyError::MailFormat(
            "Couldn't convert a local part ('mailbox') in an Address to UTF-8",
        ))?
        .to_string();

    let address_host = match address.host.as_ref() {
        Some(x) => x,
        // Couldn't get this to trigger in testing
        None => Err(MyError::MailFormat("Address Host Missing"))?,
    };

    let host = std::str::from_utf8(address_host)
        .change_context(MyError::MailFormat(
            "Couldn't convert a host in an Address to UTF-8",
        ))?
        .to_string();

    Ok(format!("\"{name}\" <{localpart}@{host}>"))
}

fn check_matcher_part(mp: MatcherPart, mail: &Mail) -> bool {
    match mp {
        MatcherPart::From(regex) => {
            if regex.is_match(&mail.from_addr) {
                return true;
            }
        }
        MatcherPart::Subject(regex) => {
            if regex.is_match(&mail.subject) {
                return true;
            }
        }
    }
    false
}

#[tracing::instrument]
fn match_mail(name: &str, matchers: &Vec<Filter>, mail: &Mail) -> bool {
    for matcher in matchers {
        match matcher {
            Filter::Match(match_part) => {
                if !check_matcher_part(match_part.clone(), mail) {
                    return false;
                }
            }
            Filter::UnMatch(match_part) => {
                if check_matcher_part(match_part.clone(), mail) {
                    return false;
                }
            }
        }
    }

    if enabled!(Level::TRACE) {
        println!(
            "Mail with from addr \n\t{}\n and subject \n\t{}\n was matched by {name}\n",
            mail.from_addr, mail.subject
        );
    }
    return true;
}

#[tracing::instrument(skip(mail))]
fn get_match_data<'a>(
    mail: &'a imap::types::Fetch,
) -> Option<(Uid, String, String, time::OffsetDateTime)> {
    let envelope = mail.envelope().expect("Mail did not have an envelope!");
    let uid: Uid = mail.uid.expect("Mail has no UID").into();

    //let mail_id = match envelope.mail_id {
    //    Some(ref x) => std::str::from_utf8(x)
    //        .expect("Mail ID was not valid utf-8")
    //        .to_string(),
    //    None => format!("NO MAIL ID FOUND for uid {}", mail.uid).to_owned(),
    //};

    let from_addr_temp = addresses_to_string(envelope.from.as_ref());

    let subject_temp = match envelope.subject {
        Some(ref x) => std::str::from_utf8(x)
            .change_context(MyError::MailFormat("Mail Subject was not valid utf-8")),
        None => Err(MyError::MailFormat("No Subject found").into()),
    };

    let raw_date = match envelope.date {
        Some(ref x) => std::str::from_utf8(x)
            .change_context(MyError::MailFormat("Mail Date was not valid utf-8")),
        None => Err(MyError::MailFormat("No Date found").into()),
    };
    let date_temp = match raw_date {
        Ok(x) => time::OffsetDateTime::parse(x, &time::format_description::well_known::Rfc2822)
            .change_context(MyError::DateFormatting),
        Err(x) => Err(x),
    };

    if let (Ok(from_addr), Ok(subject), Ok(date)) = (&from_addr_temp, &subject_temp, &date_temp) {
        Some((uid, from_addr.clone(), (*subject).to_string(), *date))
    } else {
        let from_addr_str = match from_addr_temp {
            Err(x) => x.to_string(),
            Ok(x) => x,
        };
        let subject_str = match subject_temp {
            Err(x) => x.to_string(),
            Ok(x) => x.to_string(),
        };
        let date_str = match date_temp {
            Err(x) => x.to_string(),
            Ok(x) => x.to_string(),
        };
        warn!("Bad email, skipping: from_addr: '{from_addr_str}', subject: {subject_str}, date: {date_str}");
        None
    }
}

fn get_mails(
    imap_session: &mut imap::Session<Box<dyn imap::ImapConnection>>,
    uids: &Vec<Uid>,
) -> Vec<Mail> {
    debug!("IMAP search results: {uids:?}");

    info!(
        "Fetching {} mails from IMAP server; this may take a while.",
        uids.len()
    );

    let mut mails = Vec::new();

    let uids_list = uids
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");

    let raw_mails = imap_session
        .uid_fetch(uids_list, "(ENVELOPE)")
        .expect("Couldn't fetch mails!");

    for mail in raw_mails.iter() {
        if let Some((uid, from_addr, subject, date)) = get_match_data(mail) {
            mails.push(Mail {
                uid,
                subject,
                from_addr,
                date,
            });
        }
    }

    info!("Done fetching and processing {} mails", uids.len());

    mails
}

#[tracing::instrument(skip(matcher_sets,imap_session), fields(matcher_sets_count = matcher_sets.len()))]
fn move_to_storage(
    imap_session: &mut imap::Session<Box<dyn imap::ImapConnection>>,
    matcher_sets: Vec<Handler>,
    inbox_name: &str,
    storage_folder_name: &str,
    days_back: i64,
    noop: bool,
) -> Result<(), MyError> {
    imap_session
        .select(inbox_name)
        .change_context(MyError::Imap)?;

    #[allow(clippy::needless_late_init)]
    let odt_formatted: String;

    if get_environment() == amcheck::configuration::Environment::Test {
        // For testing, just statically go back far enough to cover everything that's in there
        odt_formatted = "SINCE 01-Jan-2000".to_string();
    } else {
        // Generate a date like "SINCE 02-Sep-2023" that goes back 2 months-ish
        let date_format = time::format_description::parse("SINCE [day]-[month repr:short]-[year]")
            .change_context(MyError::DateFormatting)?;
        let odt = time::OffsetDateTime::now_local()
            .change_context(MyError::DateFormatting)?
            .checked_sub(time::Duration::days(days_back))
            .ok_or(MyError::DateSubtraction(days_back))?;
        odt_formatted = odt
            .format(&date_format)
            .change_context(MyError::DateFormatting)?;
    }

    debug!("IMAP search string: {odt_formatted}");

    let uids =
        my_uid_search(imap_session, odt_formatted).expect("Could not search for recent mails!");

    let mails = get_mails(imap_session, &Vec::from_iter(uids));

    let mut storables = Vec::new();

    for mail in mails {
        trace!(
            "Mail uid {}: from {}, subj {}",
            mail.uid,
            mail.from_addr,
            mail.subject
        );

        for matcher_set in &matcher_sets {
            // Special case: empty matcher sets are ignored during the move phase, but treated as
            // matching everything during the check phase
            if !matcher_set.filters.is_empty()
                && match_mail(&matcher_set.name, &matcher_set.filters, &mail)
            {
                info!(
                    "Marking mail to move to storage from set {}: From {}, subj {}",
                    matcher_set.name, mail.from_addr, mail.subject
                );
                storables.push(mail.uid.to_string());
                break;
            }
        }
    }

    if storables.is_empty() {
        info!("No mails to move.");
    } else if noop {
        info!(
            "In no-op mode, not moving {} mails to storage.",
            storables.len()
        );
    } else {
        // Check if the storage folder exists
        let names = imap_session
            .list(Some(""), Some(storage_folder_name))
            .change_context(MyError::Imap)?;

        if names.is_empty() {
            info!("{storage_folder_name} doesn't exist, creating");
            imap_session
                .create(storage_folder_name)
                .change_context(MyError::Imap)?;
        }

        info!("Moving {} mails to storage.", storables.len());
        // imap.mv returns no information at all except failure
        imap_session
            .uid_mv(storables.join(","), storage_folder_name)
            .change_context(MyError::Imap)?;
    }

    Ok(())
}

#[tracing::instrument(skip(matcher_sets, imap_session))]
fn check_storage(
    imap_session: &mut imap::Session<Box<dyn imap::ImapConnection>>,
    matcher_sets: Vec<Handler>,
    storage_folder_name: &str,
    noop: bool,
    gmail_delete_hack: bool,
) -> Result<(), MyError> {
    imap_session
        .select(storage_folder_name)
        .change_context(MyError::Imap)?;

    debug!("Pulling list of IMAP UIDs.");
    let uids = my_uid_search(imap_session, "ALL").expect("Could not search for recent mails!");

    let mails = get_mails(imap_session, &Vec::from_iter(uids));

    let mut check_states = CheckStates::default();

    // Walk through the list of checks
    for matcher_set in &matcher_sets {
        if matches!(matcher_set.checker_tree, CheckerTree::Stop) {
            continue;
        }

        let mut checkables = Vec::new();

        debug!("Running matches for {}", matcher_set.name);

        // Check mails for basic matching; are these the ones we care about for this check?
        //
        // This means we run over every mail once for each check, but that can't really be helped.
        for mail in &mails {
            trace!(
                "Mail uid {}: from {}, subj {}",
                mail.uid,
                mail.from_addr,
                mail.subject
            );

            if match_mail(&matcher_set.name, &matcher_set.filters, mail) {
                checkables.push(mail);
            }
        }

        // Now that we have the mails that are relevant to this check, actually run the check(s)

        if enabled!(Level::TRACE) {
            println!("\n\n-------------------------------------\n\n");
        }

        let path = "".to_string();

        run_check_tree(
            noop,
            &matcher_set.name,
            path,
            &mut check_states,
            &matcher_set.checker_tree,
            imap_session,
            &checkables,
            gmail_delete_hack,
        )?;
    }

    // Drop all mails that have been deleted from other rules from our state data
    for entry in &mut check_states.entries {
        entry
            .mails
            .retain(|m| !check_states.deleted_uids.contains(&m.uid));
    }

    warn!(
        "amcheck check complete: {} checks failing, {} mails flagged",
        check_states.entries.len(),
        check_states
            .entries
            .iter()
            .map(|e| e.mails.len())
            .sum::<usize>()
    );

    write_state(&check_states.entries)?;

    Ok(())
}

// Read the state file
fn read_state() -> Result<Vec<CheckState>, MyError> {
    let state_path =
        std::env::var("AMCHECK_STATE_FILE").unwrap_or_else(|_| "./amcheck_state.json".into());
    let data = std::fs::read_to_string(&state_path)
        .unwrap_or_else(|e| panic!("Couldn't read state file {state_path}: {e}"));
    serde_json::from_str(&data).change_context(MyError::Serde)
}

// Write out the state file
fn write_state(entries: &[CheckState]) -> Result<(), MyError> {
    let state_path =
        std::env::var("AMCHECK_STATE_FILE").unwrap_or_else(|_| "./amcheck_state.json".into());
    let json = serde_json::to_string_pretty(entries).expect("Failed to serialize check states");
    std::fs::write(&state_path, json).change_context(MyError::Serde)
}

fn print_head_of(tree: &CheckerTree) -> String {
    match tree {
        CheckerTree::Stop => "Stop".to_string(),
        CheckerTree::Action(x) => format!("Action {x:?}"),
        CheckerTree::MatchCheck(x) => format!("MatchCheck {:?}", x.matchers),
        CheckerTree::DateCheck(x) => format!("DateCheck {} days", x.days),
        CheckerTree::CountCheck(x) => format!("CountCheck {} mails", x.count),
        CheckerTree::BodyCheckAny(x) => format!("BodyCheckAny {:?}", x.strings),
        CheckerTree::BodyCheckAll(x) => format!("BodyCheckAll {:?}", x.strings),
        CheckerTree::BodyCheckRegex(x) => format!("BodyCheckRegex {:?}", x.regex),
    }
}

#[tracing::instrument(skip(imap_session, uids))]
fn delete_mails(
    noop: bool,
    name: &str,
    imap_session: &mut imap::Session<Box<dyn imap::ImapConnection>>,
    uids: &Vec<Uid>,
    gmail_delete_hack: bool,
) -> Result<(), MyError> {
    if uids.is_empty() {
        Ok(())
    } else {
        let uids_list = uids
            .iter()
            .map(|x| x.to_string())
            .collect::<Vec<_>>()
            .join(",");

        if noop {
            info!(
                "In noop mode, not deleting {} mails for check '{name}'",
                uids.len()
            );
        } else {
            info!("Deleting {} mails for check '{name}'", uids.len());

            if gmail_delete_hack {
                // As of Dec 2024, (1) deleting things in gmail doesn't actually
                // delete them, even if you have your imap settings correct and (2)
                // move to trash crashes (see
                // https://github.com/d99kris/nmail/issues/172 ) ; this works
                // around both issues.
                imap_session
                    .uid_copy(&uids_list, "[Gmail]/Trash")
                    .change_context(MyError::Imap)?;
                imap_session.expunge().change_context(MyError::Imap)?;
            }

            imap_session
                .uid_store(&uids_list, "+FLAGS (\\Deleted)")
                .change_context(MyError::Imap)?;
            imap_session.expunge().change_context(MyError::Imap)?;
        }

        Ok(())
    }
}

fn branch_path(path: &str, node_desc: &str, branch_name: &str, mail_count: usize) -> String {
    if path.is_empty() {
        format!("{node_desc} -> {branch_name} ({mail_count} mails)")
    } else {
        format!("{path} / {node_desc} -> {branch_name} ({mail_count} mails)")
    }
}

#[tracing::instrument(skip(checker_tree, mails, imap_session, check_states), fields(tree_head_type = print_head_of(checker_tree)), level="error")]
fn run_check_tree(
    noop: bool,
    name: &str,
    path: String,
    check_states: &mut CheckStates,
    checker_tree: &CheckerTree,
    imap_session: &mut imap::Session<Box<dyn imap::ImapConnection>>,
    mails: &Vec<&Mail>,
    gmail_delete_hack: bool,
) -> Result<(), MyError> {
    // NOTE: Do *not* wrap this in a mails.is_empty(), because we want to fail counts that have 0
    // matches
    match checker_tree {
        CheckerTree::Stop => {
            debug!("Stop node on checker_tree");
        }
        CheckerTree::Action(action) => {
            debug!(
                "Start of Action for action {action:#?}, against {} mails",
                mails.len()
            );

            match action {
                Action::Alert => {
                    let mut state_mails: Vec<Mail> = mails.iter().map(|m| (**m).clone()).collect();
                    state_mails.sort_by_key(|m: &Mail| std::cmp::Reverse(m.date));

                    check_states.entries.push(CheckState {
                        check_name: name.to_string(),
                        path,
                        mails: state_mails,
                    });

                    warn!("CHECK FAILED for check '{name}' for {} mails; details for first 10 (or fewer) mails follows", mails.len());
                    for mail in mails.iter().take(10) {
                        info!("CHECK FAILED DETAILS for check '{name}': mail from '{}' with subject '{}' and date '{}'!", mail.from_addr, mail.subject, mail.date);
                    }
                }
                Action::Nothing => {}
                Action::Success => {
                    info!("Check '{name}' passed with {} mails", mails.len());
                }
                Action::Delete => {
                    let uids = mails.iter().map(|x| x.uid).collect::<Vec<_>>();

                    if !noop {
                        check_states.deleted_uids.extend(uids.iter().copied());
                    }

                    delete_mails(noop, name, imap_session, &uids, gmail_delete_hack)?;
                }
            }
        }
        CheckerTree::MatchCheck(check) => {
            debug!(
                "Start of MatchCheck for checks {:#?}, checking {} mails",
                check.matchers,
                mails.len()
            );

            let mut matched = Vec::new();
            let mut not_matched = Vec::new();

            if !mails.is_empty() {
                // Given the matchers, build a list of mails that do and do not match
                for mail in mails {
                    if match_mail(name, &check.matchers, mail) {
                        matched.push(*mail);
                    } else {
                        not_matched.push(*mail);
                    }
                }
            }

            debug!(
                "End of MatchCheck for checks {:#?}; {} mails matched and {} mails not_matched",
                check.matchers,
                matched.len(),
                not_matched.len()
            );

            // Dispatch the two lists down the tree
            if !matched.is_empty() || check.empty_ok == MatchEmpty::Matched {
                run_check_tree(
                    noop,
                    name,
                    branch_path(
                        &path,
                        &print_head_of(checker_tree),
                        "matched",
                        matched.len(),
                    ),
                    check_states,
                    &check.matched,
                    imap_session,
                    &matched,
                    gmail_delete_hack,
                )?;
            }
            if !not_matched.is_empty() || check.empty_ok == MatchEmpty::NotMatched {
                run_check_tree(
                    noop,
                    name,
                    branch_path(
                        &path,
                        &print_head_of(checker_tree),
                        "not matched",
                        not_matched.len(),
                    ),
                    check_states,
                    &check.not_matched,
                    imap_session,
                    &not_matched,
                    gmail_delete_hack,
                )?;
            }
        }
        CheckerTree::DateCheck(check) => {
            debug!(
                "Start of DateCheck for days ago {}, checking {} mails",
                check.days,
                mails.len()
            );

            // Build a list of mails with dates before and after the given number of days ago
            let mut older = Vec::new();
            let mut younger = Vec::new();

            if !mails.is_empty() {
                for mail in mails {
                    let odt = time::OffsetDateTime::now_local()
                        .change_context(MyError::DateFormatting)?
                        .checked_sub(time::Duration::days(i64::from(check.days)))
                        .ok_or(MyError::DateSubtraction(i64::from(check.days)))?;

                    trace!("Checking if mail date {:?} for uid {}: from_addr: {}, subject: {} is older/younger than target date {odt:?}", mail.date, mail.uid, mail.from_addr, mail.subject);

                    // An older mail has a smaller date, so smaller mail_date is true
                    if mail.date < odt {
                        older.push(*mail);
                    } else {
                        // Technically "younger or equal", but whatever
                        younger.push(*mail);
                    }
                }

                debug!(
                    "End of DateCheck for days ago {}; {} mails matched and {} mails not_matched",
                    check.days,
                    older.len(),
                    younger.len()
                );
            }

            if !older.is_empty() || check.empty_ok == DateEmpty::OlderThan {
                run_check_tree(
                    noop,
                    name,
                    branch_path(
                        &path,
                        &print_head_of(checker_tree),
                        "older than",
                        older.len(),
                    ),
                    check_states,
                    &check.older_than,
                    imap_session,
                    &older,
                    gmail_delete_hack,
                )?;
            }
            if !younger.is_empty() || check.empty_ok == DateEmpty::YoungerThan {
                run_check_tree(
                    noop,
                    name,
                    branch_path(
                        &path,
                        &print_head_of(checker_tree),
                        "younger than",
                        younger.len(),
                    ),
                    check_states,
                    &check.younger_than,
                    imap_session,
                    &younger,
                    gmail_delete_hack,
                )?;
            }
        }
        CheckerTree::BodyCheckAny(check) => {
            let mut matched = Vec::new();
            let mut not_matched = Vec::new();

            debug!(
                "Start of BodyCheckAny for strings {:#?}, checking {} mails",
                check.strings,
                mails.len()
            );

            if !mails.is_empty() {
                let uids: Vec<Uid> = mails.iter().map(|x| x.uid).collect();
                let uids_list = uids
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",");

                let search_string: String;

                if check.strings.is_empty() {
                    warn!("List of strings for BodyCheckAny check '{name}' is empty; terminating tree here.");
                    return Ok(());
                } else if check.strings.len() == 1 {
                    search_string = format!("BODY \"{}\"", check.strings[0]);
                } else {
                    search_string = check.strings[1..]
                        .iter()
                        .fold(format!("BODY \"{}\"", check.strings[0]), |acc, x| {
                            format!("OR (BODY \"{x}\") ({acc})")
                        });
                }

                debug!("In BodyCheckAny '{name}', search string is {search_string}.");

                // Get the list of all UIDs that match the body text in question across the mails in
                // question
                let body_text_uids =
                    my_uid_search(imap_session, format!("UID {uids_list} {search_string}"))
                        .unwrap_or_else(|x| {
                            panic!(
                    "Could not BodyCheckAny for mail bodies with strings {:?}, error: {x:?}!",
                    check.strings,
                )
                        });

                for mail in mails {
                    if body_text_uids.contains(&mail.uid) {
                        matched.push(*mail);
                    } else {
                        not_matched.push(*mail);
                    }
                }
            }

            debug!(
                "End of BodyCheckAny for strings {:#?}; {} mails matched and {} mails not_matched",
                check.strings,
                matched.len(),
                not_matched.len()
            );

            if !matched.is_empty() || check.empty_ok == MatchEmpty::Matched {
                run_check_tree(
                    noop,
                    name,
                    branch_path(
                        &path,
                        &print_head_of(checker_tree),
                        "matched",
                        matched.len(),
                    ),
                    check_states,
                    &check.matched,
                    imap_session,
                    &matched,
                    gmail_delete_hack,
                )?;
            }
            if !not_matched.is_empty() || check.empty_ok == MatchEmpty::NotMatched {
                run_check_tree(
                    noop,
                    name,
                    branch_path(
                        &path,
                        &print_head_of(checker_tree),
                        "not matched",
                        not_matched.len(),
                    ),
                    check_states,
                    &check.not_matched,
                    imap_session,
                    &not_matched,
                    gmail_delete_hack,
                )?;
            }
        }
        CheckerTree::BodyCheckAll(check) => {
            debug!(
                "Start of BodyCheckAll for strings {:#?}, checking {} mails",
                check.strings,
                mails.len()
            );

            let mut matched = Vec::new();
            let mut not_matched = Vec::new();

            if !mails.is_empty() {
                let uids: Vec<Uid> = mails.iter().map(|x| x.uid).collect();
                let uids_list = uids
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",");

                let search_string: String;

                if check.strings.is_empty() {
                    warn!("List of strings for BodyCHeckAll check '{name}' is empty; terminating tree here.");
                    return Ok(());
                } else if check.strings.len() == 1 {
                    search_string = format!("BODY \"{}\"", check.strings[0]);
                } else {
                    search_string = check.strings[1..]
                        .iter()
                        .fold(format!("BODY \"{}\"", check.strings[0]), |acc, x| {
                            format!("BODY \"{x}\" {acc}")
                        });
                }

                let final_search = format!("UID {uids_list} {search_string}");
                debug!(
                    "In BodyCheckAll '{name}', search string is: {}",
                    final_search
                );

                // Get the list of all UIDs that match the body text in question across the mails in
                // question
                let body_text_uids =
                    my_uid_search(imap_session, final_search).unwrap_or_else(|x| {
                        panic!(
                    "Could not BodyCheckAll for mail bodies with strings {:?}, error: {x:?}!",
                    check.strings,
                )
                    });

                for mail in mails {
                    if body_text_uids.contains(&mail.uid) {
                        matched.push(*mail);
                    } else {
                        not_matched.push(*mail);
                    }
                }
            }

            debug!(
                "End of BodyCheckAll for strings {:#?}; {} mails matched and {} mails not_matched",
                check.strings,
                matched.len(),
                not_matched.len()
            );

            if !matched.is_empty() || check.empty_ok == MatchEmpty::Matched {
                run_check_tree(
                    noop,
                    name,
                    branch_path(
                        &path,
                        &print_head_of(checker_tree),
                        "matched",
                        matched.len(),
                    ),
                    check_states,
                    &check.matched,
                    imap_session,
                    &matched,
                    gmail_delete_hack,
                )?;
            }
            if !not_matched.is_empty() || check.empty_ok == MatchEmpty::NotMatched {
                run_check_tree(
                    noop,
                    name,
                    branch_path(
                        &path,
                        &print_head_of(checker_tree),
                        "not matched",
                        not_matched.len(),
                    ),
                    check_states,
                    &check.not_matched,
                    imap_session,
                    &not_matched,
                    gmail_delete_hack,
                )?;
            }
        }
        CheckerTree::BodyCheckRegex(check) => {
            debug!(
                "Start of BodyCheckRegex for regex {}, checking {} mails",
                check.regex,
                mails.len()
            );

            let mut matched = Vec::new();
            let mut not_matched = Vec::new();

            if !mails.is_empty() {
                let mut mails_by_uid: HashMap<u32, &Mail> = HashMap::new();
                for mail in mails {
                    mails_by_uid.insert(u32::from(mail.uid), *mail);
                }

                let uids: Vec<Uid> = mails.iter().map(|x| x.uid).collect();
                let uids_list = uids
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",");

                let mail_bodies = imap_session
                    .uid_fetch(&uids_list, "BODY.PEEK[TEXT]")
                    .expect("Couldn't fetch mail for body check!");

                if mail_bodies.len() != uids.len() {
                    error!("Couldn't retrieve the right number of mails; count retrieved: {}, count requested: {}, uid list: {uids_list}.", mail_bodies.len(), uids.len());
                    panic!();
                }

                for mail in mail_bodies.iter() {
                    let uid: Uid = mail
                        .uid
                        .unwrap_or_else(|| panic!("Mail has no uid\n\nmail: {mail:?}"))
                        .into();

                    let assoc_mail = &mails_by_uid[&(u32::from(uid))];

                    let body = match mail.text() {
                        Some(x) => std::str::from_utf8(x)
                            .unwrap_or_else(|err| {
                                panic!(
                                    "Mail body was not valid utf-8\n\nerror is: {err}\n\nfrom_addr: {}, subject: {}, date: {}",
                                    assoc_mail.from_addr,
                                    assoc_mail.subject,
                                    assoc_mail.date
                                )
                            })
                        .to_string(),
                        None => {
                            // Was not able to trigger this in testing without doing obviously wrong things
                            // like not fetching the body at all.
                            panic!(
                                "Mail has no body\n\nfrom_addr: {}, subject: {}, date: {}",
                                assoc_mail.from_addr,
                                assoc_mail.subject,
                                assoc_mail.date
                            )
                        }
                    };

                    if check.regex.is_match(&body) {
                        matched.push(*assoc_mail);
                    } else {
                        not_matched.push(*assoc_mail);
                    }
                }
            }

            debug!(
                "End of BodyCheckRegex for regex {}; {} mails matched and {} mails not_matched",
                check.regex,
                matched.len(),
                not_matched.len()
            );

            // Dispatch the two lists down the tree
            if !matched.is_empty() || check.empty_ok == MatchEmpty::Matched {
                run_check_tree(
                    noop,
                    name,
                    branch_path(
                        &path,
                        &print_head_of(checker_tree),
                        "matched",
                        matched.len(),
                    ),
                    check_states,
                    &check.matched,
                    imap_session,
                    &matched,
                    gmail_delete_hack,
                )?;
            }
            if !not_matched.is_empty() || check.empty_ok == MatchEmpty::NotMatched {
                run_check_tree(
                    noop,
                    name,
                    branch_path(
                        &path,
                        &print_head_of(checker_tree),
                        "not matched",
                        not_matched.len(),
                    ),
                    check_states,
                    &check.not_matched,
                    imap_session,
                    &not_matched,
                    gmail_delete_hack,
                )?;
            }
        }

        CheckerTree::CountCheck(check) => {
            let cmp = mails.len().cmp(&usize::from(check.count));
            debug!(
                "Start of CountCheck for number {}; actual number is {}, comparitor result is {cmp:#?}",
                check.count,
                mails.len(),
            );

            match cmp {
                Ordering::Greater => {
                    run_check_tree(
                        noop,
                        name,
                        branch_path(&path, &print_head_of(checker_tree), "greater", mails.len()),
                        check_states,
                        &check.greater_than,
                        imap_session,
                        mails,
                        gmail_delete_hack,
                    )?;
                }
                Ordering::Less => {
                    run_check_tree(
                        noop,
                        name,
                        branch_path(&path, &print_head_of(checker_tree), "less", mails.len()),
                        check_states,
                        &check.less_than,
                        imap_session,
                        mails,
                        gmail_delete_hack,
                    )?;
                }
                Ordering::Equal => {
                    run_check_tree(
                        noop,
                        name,
                        branch_path(&path, &print_head_of(checker_tree), "equal", mails.len()),
                        check_states,
                        &check.equal,
                        imap_session,
                        mails,
                        gmail_delete_hack,
                    )?;
                }
            };
        }
    }

    Ok(())
}
