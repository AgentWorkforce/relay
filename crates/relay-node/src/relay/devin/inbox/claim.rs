//! Exclusive claiming and state transitions for Devin inbox records.

use super::*;

/// Claim only a message the controller independently knows belongs to its
/// current registered delivery. `message_id` is the Relay message ID, not the
/// delivery ID; the controller must establish that association separately.
/// A session ID alone is not account authority:
/// the global legacy inbox can contain mail staged by another installation.
pub fn claim_exact(
    config: &DevinConfig,
    session: &str,
    message_id: &str,
    expected_text: &str,
    consumer: &Consumer,
) -> io::Result<Option<Claim>> {
    claim_exact_if(config, session, message_id, expected_text, consumer, || {
        true
    })
}

/// Like `claim_exact`, but rechecks the caller's current authority after
/// acquiring the journal lock, immediately before the claim is created.
/// `admit` must use memory-only policy reads and never enter this journal.
pub fn claim_exact_if(
    config: &DevinConfig,
    session: &str,
    message_id: &str,
    expected_text: &str,
    consumer: &Consumer,
    mut admit: impl FnMut() -> bool,
) -> io::Result<Option<Claim>> {
    if message_id.is_empty() {
        return Err(invalid("missing Devin message ID"));
    }
    let inbox = config.inbox();
    let path = inbox.join(message_file(session, message_id));
    let mut claims = claim_using_checked(
        &inbox,
        session,
        consumer,
        Selection {
            paths: vec![path],
            expected: Some(expected_text),
            limit: 1,
        },
        &mut publish_record,
        &mut || Ok(admit()),
    )?;
    Ok(claims.pop())
}

/// Pins the exact source-stage object in addition to the caller's policy.
/// This private guard performs no recursive journal acquisition.
pub(in crate::relay::devin) fn claim_origin_if(
    config: &DevinConfig,
    session: &str,
    message_id: &str,
    text: &str,
    consumer: &Consumer,
    origin: &StagedOrigin,
    mut admit: impl FnMut() -> bool,
) -> io::Result<Option<Claim>> {
    let inbox = config.inbox();
    let path = inbox.join(message_file(session, message_id));
    let mut claims = claim_using_checked(
        &inbox,
        session,
        consumer,
        Selection {
            paths: vec![path.clone()],
            expected: Some(text),
            limit: 1,
        },
        &mut publish_record,
        &mut || Ok(origin.matches_checked(&path)? && admit()),
    )?;
    Ok(claims.pop())
}

pub(in crate::relay::devin) fn claim_in(
    inbox: &Path,
    session: &str,
    consumer: &Consumer,
    limit: usize,
) -> io::Result<Vec<Claim>> {
    if !is_session_id(session) {
        return Err(invalid("invalid Devin session"));
    }
    if limit == 0 {
        return Ok(Vec::new());
    }
    if !matches!(consumer, Consumer::Hook { .. }) {
        return Err(invalid("ACP claims require an exact controller delivery"));
    }
    claim_selected(
        inbox,
        session,
        consumer,
        staged_paths(inbox, session)?
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .is_some_and(|name| !inbox.join(CLAIMED).join(name).exists())
            })
            .collect(),
        None,
        limit.min(MAX_BATCH),
    )
}

fn claim_selected(
    inbox: &Path,
    session: &str,
    consumer: &Consumer,
    paths: Vec<PathBuf>,
    expected: Option<&str>,
    limit: usize,
) -> io::Result<Vec<Claim>> {
    claim_using(
        inbox,
        session,
        consumer,
        paths,
        expected,
        limit,
        &mut publish_record,
    )
}

pub(super) fn publish_record(file: &mut File, record: &Record, directory: &Path) -> io::Result<()> {
    serde_json::to_writer(&mut *file, record)
        .map_err(|_| invalid("could not write Devin claim"))?;
    file.sync_all()?;
    private_fs::sync_dir(directory)
}

pub(super) fn claim_nonce() -> io::Result<String> {
    #[cfg(test)]
    test_sync::io_event("claim-nonce")?;
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut nonce = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            nonce.push('-');
        }
        nonce.push_str(&format!("{byte:02x}"));
    }
    Ok(nonce)
}

pub(super) fn create_claim_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    private_fs::private(&mut options).open(path)
}

pub(super) fn claim_using(
    inbox: &Path,
    session: &str,
    consumer: &Consumer,
    paths: Vec<PathBuf>,
    expected: Option<&str>,
    limit: usize,
    publish: &mut impl FnMut(&mut File, &Record, &Path) -> io::Result<()>,
) -> io::Result<Vec<Claim>> {
    claim_using_checked(
        inbox,
        session,
        consumer,
        Selection {
            paths,
            expected,
            limit,
        },
        publish,
        &mut || Ok(true),
    )
}

/// The staged files to claim, at most `limit` of them. With `expected`, a
/// file whose text differs is an error.
pub(super) struct Selection<'a> {
    pub(super) paths: Vec<PathBuf>,
    pub(super) expected: Option<&'a str>,
    pub(super) limit: usize,
}

struct ClaimContext<'a> {
    inbox: &'a Path,
    directory: &'a Path,
    session: &'a str,
    consumer: &'a Consumer,
    expected: Option<&'a str>,
    claimed_tick_ms: u64,
    hook: bool,
}

enum ClaimStep {
    Claimed(Claim),
    Skip,
    Stop,
}

fn record_uncertainty(file: &mut File, record: Record, directory: &Path) {
    // The exclusive record may already be visible. Do not leave a live
    // consumer looking as though it received a failed handoff. If this write
    // also fails, an unreadable record or the bounded unsubmitted deadline
    // still reports uncertainty, never a replay.
    let uncertain = Record {
        state: State::InDoubt,
        text: None,
        ..record
    };
    let _ = file
        .seek(SeekFrom::Start(0))
        .and_then(|_| file.set_len(0))
        .and_then(|_| {
            serde_json::to_writer(&mut *file, &uncertain)
                .map_err(|_| invalid("could not record Devin uncertainty"))
        })
        .and_then(|_| file.sync_all())
        .and_then(|_| private_fs::sync_dir(directory));
}

fn remove_staged(staged: &Path) -> io::Result<()> {
    #[cfg(test)]
    let removed = test_sync::remove_stage(staged).and_then(|_| std::fs::remove_file(staged));
    #[cfg(not(test))]
    let removed = std::fs::remove_file(staged);
    removed
}

fn hook_or_err<T>(result: io::Result<T>, hook: bool) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(_) if hook => Ok(None),
        Err(error) => Err(error),
    }
}

fn open_exclusive_claim(path: &Path, hook: bool) -> io::Result<Option<File>> {
    // create_new provides exclusive ownership on Unix AND Windows. Never
    // use an overwriting rename or a check-then-rename as the claim.
    match create_claim_file(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(_) if hook => Ok(None),
        Err(e) => Err(e),
    }
}

fn fail_claim(
    file: &mut File,
    record: Record,
    directory: &Path,
    hook: bool,
    error: io::Error,
) -> io::Result<ClaimStep> {
    record_uncertainty(file, record, directory);
    if hook {
        Ok(ClaimStep::Skip)
    } else {
        Err(error)
    }
}

fn finish_claim(
    ctx: &ClaimContext<'_>,
    staged: &Path,
    name: &str,
    text: String,
    nonce: String,
    mut file: File,
    publish: &mut impl FnMut(&mut File, &Record, &Path) -> io::Result<()>,
) -> io::Result<ClaimStep> {
    let path = ctx.directory.join(name);
    let receipt = Receipt {
        nonce,
        session: ctx.session.into(),
        file: name.into(),
        digest: hash(&text),
        consumer: ctx.consumer.clone(),
    };
    let record = Record {
        version: 2,
        claimed_tick_ms: ctx.claimed_tick_ms,
        receipt: receipt.clone(),
        body_digest: body_digest(&text),
        state: State::Claimed,
        text: Some(text.clone()),
    };
    if let Err(error) = publish(&mut file, &record, ctx.directory) {
        return fail_claim(&mut file, record, ctx.directory, ctx.hook, error);
    }
    // An older hook binary does not understand claims. If its staged bytes
    // cannot be removed, withhold this new handoff rather than giving both
    // versions the text. The durable claim stays uncertain.
    if let Err(error) = remove_staged(staged) {
        return fail_claim(&mut file, record, ctx.directory, ctx.hook, error);
    }
    let _ = private_fs::sync_dir(ctx.inbox);
    Ok(ClaimStep::Claimed(Claim {
        receipt,
        text,
        path,
    }))
}

fn claim_one(
    ctx: &ClaimContext<'_>,
    staged: &Path,
    slots: &mut usize,
    publish: &mut impl FnMut(&mut File, &Record, &Path) -> io::Result<()>,
    admit: &mut impl FnMut() -> io::Result<bool>,
) -> io::Result<ClaimStep> {
    let Some(name) = staged
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| name_matches(ctx.session, n))
    else {
        return Ok(ClaimStep::Skip);
    };
    if ctx.directory.join(name).exists() {
        return Ok(ClaimStep::Skip);
    }
    let Some(text) = hook_or_err(staged_text(staged), ctx.hook)? else {
        return Ok(ClaimStep::Skip);
    };
    if ctx.expected.is_some_and(|expected| text != expected) {
        return Err(invalid(
            "Devin staged content does not match the controller's delivery",
        ));
    }
    if !admit()? {
        return Ok(ClaimStep::Stop);
    }
    let Some(nonce) = hook_or_err(claim_nonce(), ctx.hook)? else {
        return Ok(ClaimStep::Skip);
    };
    let path = ctx.directory.join(name);
    let Some(file) = open_exclusive_claim(&path, ctx.hook)? else {
        return Ok(ClaimStep::Skip);
    };
    *slots -= 1;
    finish_claim(ctx, staged, name, text, nonce, file, publish)
}

fn claim_using_checked(
    inbox: &Path,
    session: &str,
    consumer: &Consumer,
    selection: Selection<'_>,
    publish: &mut impl FnMut(&mut File, &Record, &Path) -> io::Result<()>,
    admit: &mut impl FnMut() -> io::Result<bool>,
) -> io::Result<Vec<Claim>> {
    let Selection {
        paths,
        expected,
        limit,
    } = selection;
    if !is_session_id(session) {
        return Err(invalid("invalid Devin session"));
    }
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    private_dir(inbox)?;
    let directory = inbox.join(CLAIMED);
    private_dir(&directory)?;
    // Readers share this lock so they cannot mistake a new record's write
    // window for corruption. A crashed writer leaves an explicitly ambiguous
    // record, which readers report as in doubt after the lock is released.
    let _journal = journal_lock(inbox, true)?;
    prune_settled(&directory)?;
    let count = claim_count(&directory)?;
    if count >= MAX_CLAIMS {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Devin claim journal is full; messages remain queued",
        ));
    }
    let ctx = ClaimContext {
        inbox,
        directory: &directory,
        session,
        consumer,
        expected,
        claimed_tick_ms: monotonic_ms()?,
        hook: matches!(consumer, Consumer::Hook { .. }),
    };
    let mut claimed = Vec::new();
    let mut slots = MAX_CLAIMS - count;
    let max_claims = limit.min(MAX_BATCH);
    for staged in paths {
        if slots == 0 || claimed.len() >= max_claims {
            break;
        }
        match claim_one(&ctx, &staged, &mut slots, publish, admit)? {
            ClaimStep::Claimed(claim) => claimed.push(claim),
            ClaimStep::Skip => {}
            ClaimStep::Stop => return Ok(claimed),
        }
    }
    Ok(claimed)
}

pub(super) fn transition(inbox: &Path, receipt: &Receipt, state: State) -> io::Result<()> {
    transition_if(inbox, receipt, state, || true)
}

fn transition_if(
    inbox: &Path,
    receipt: &Receipt,
    state: State,
    admit: impl FnOnce() -> bool,
) -> io::Result<()> {
    if !name_matches(&receipt.session, &receipt.file) {
        return Err(invalid("invalid Devin receipt"));
    }
    let path = inbox.join(CLAIMED).join(&receipt.file);
    let _journal = journal_lock(inbox, true)?;
    let mut file = open_record(&path, true)?;
    file.lock_exclusive()?;
    let mut record = read_record(&mut file, &receipt.session, &receipt.file)?;
    if record.receipt != *receipt {
        return Err(invalid("Devin claim generation changed"));
    }
    if !admit() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Devin admission was revoked",
        ));
    }
    if record.state == state {
        file.sync_all()?;
        if matches!(record.state, State::Delivered | State::Undelivered) {
            cleanup_staged(inbox, receipt);
        }
        return Ok(());
    }
    if record.state == State::Claimed && state == State::Submitted && !awaiting_submission(&record)
    {
        return Err(invalid(
            "Devin claim submission deadline passed; outcome is in doubt",
        ));
    }
    let allowed = record.state == state
        || matches!(
            (&record.state, &state),
            (
                State::Claimed,
                State::Submitted | State::Undelivered | State::InDoubt
            ) | (
                State::Submitted,
                State::Delivered | State::Undelivered | State::InDoubt
            )
        );
    if !allowed {
        return Err(invalid("invalid Devin claim transition"));
    }
    record.state = state;
    if matches!(
        record.state,
        State::Delivered | State::Undelivered | State::InDoubt
    ) {
        record.text = None;
    }
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    serde_json::to_writer(&mut file, &record)
        .map_err(|_| invalid("could not settle Devin claim"))?;
    file.sync_all()?;
    if matches!(record.state, State::Delivered | State::Undelivered) {
        cleanup_staged(inbox, receipt);
    }
    Ok(())
}

fn cleanup_staged(inbox: &Path, receipt: &Receipt) {
    let _ = terminal_cleanup::stage(inbox, receipt);
}

/// Persist immediately before provider submission, after current authorization
/// and held-child checks. A lost response or child disconnect must not replay it.
pub fn submitted(config: &DevinConfig, receipt: &Receipt) -> io::Result<()> {
    transition(&config.inbox(), receipt, State::Submitted)
}

/// Final current-policy check under the acquired journal and claim locks.
/// An already-issued submission is not re-authorized by this operation.
pub fn submitted_if(
    config: &DevinConfig,
    receipt: &Receipt,
    admit: impl FnOnce() -> bool,
) -> io::Result<()> {
    transition_if(&config.inbox(), receipt, State::Submitted, admit)
}

/// The caller must hold a correlated positive provider insertion confirmation.
pub fn delivered(config: &DevinConfig, receipt: &Receipt) -> io::Result<()> {
    transition(&config.inbox(), receipt, State::Delivered)
}

pub fn in_doubt(config: &DevinConfig, receipt: &Receipt) -> io::Result<()> {
    transition(&config.inbox(), receipt, State::InDoubt)
}

/// Only for a confirmed non-submission; revocation never silently requeues it.
pub fn undelivered(config: &DevinConfig, receipt: &Receipt) -> io::Result<()> {
    transition(&config.inbox(), receipt, State::Undelivered)
}
