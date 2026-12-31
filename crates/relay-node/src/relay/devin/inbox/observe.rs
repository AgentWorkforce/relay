//! Observing Devin inbox claim state and settling lifecycle hook claims.

use super::*;

pub fn observe_claim(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    session: &str,
    message_id: &str,
    text: &str,
) -> Option<InjectOutcome> {
    observe(
        &config.inbox(),
        table,
        session,
        &message_file(session, message_id),
        text,
    )
}

pub(in crate::relay::devin) fn observe(
    inbox: &Path,
    table: &dyn ProcessTable,
    session: &str,
    name: &str,
    text: &str,
) -> Option<InjectOutcome> {
    if !name_matches(session, name) {
        return Some(InjectOutcome::Refused(
            "Invalid Devin claim identity.".into(),
        ));
    }
    let path = inbox.join(CLAIMED).join(name);
    if std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return None;
    }
    Some(match journal_lock(inbox, true) {
        Ok(_guard) => observed(
            observation_record(&path, session, name, table),
            table,
            Some(text),
        ),
        Err(error) => observed(Err(error), table, Some(text)),
    })
}

// Core's redrive identifies the Relay message, whose generated reply hints can
// change between attempts. Exact byte checks remain mandatory for managed
// claims/receipts, but do not invalidate an existing source-owned handoff.
// The caller already holds the route/claim journal exclusively.
pub(in crate::relay::devin) fn observe_source_locked(
    inbox: &Path,
    table: &dyn ProcessTable,
    session: &str,
    name: &str,
    text: &str,
) -> Option<InjectOutcome> {
    let path = inbox.join(CLAIMED).join(name);
    if std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return None;
    }
    let record = observation_record(&path, session, name, table);
    Some(match record {
        Ok(record) if record.body_digest != body_digest(text) => InjectOutcome::Refused(
            "The same Devin message ID was reused with a different body.".into(),
        ),
        record => observed(record, table, None),
    })
}

// The caller holds the exclusive journal lock. Only a proven dead incarnation
// or an irrevocably expired unsubmitted helper claim permits lazy scrubbing;
// a transient process lookup failure is not proof of abandonment.
fn observation_record(
    path: &Path,
    session: &str,
    name: &str,
    table: &dyn ProcessTable,
) -> io::Result<Record> {
    let mut record =
        open_record(path, false).and_then(|mut f| read_record(&mut f, session, name))?;
    let abandoned = matches!(record.state, State::Claimed | State::Submitted)
        && (record.receipt.consumer.definitely_dead(table)
            || (record.state == State::Claimed && submission_expired(&record)));
    if abandoned {
        record.state = State::InDoubt;
        record.text = None;
        let mut file = open_record(path, true)?;
        file.seek(SeekFrom::Start(0))?;
        file.set_len(0)?;
        publish_record(
            &mut file,
            &record,
            path.parent()
                .ok_or_else(|| invalid("invalid claim directory"))?,
        )?;
    }
    Ok(record)
}

pub(super) fn observed(
    record: io::Result<Record>,
    table: &dyn ProcessTable,
    text: Option<&str>,
) -> InjectOutcome {
    match record {
        Ok(record) if text.is_some_and(|text| record.receipt.digest != hash(text)) => {
            InjectOutcome::Refused("The same Devin message ID was reused with different content.".into())
        }
        Ok(record) => match record.state {
            State::Delivered => InjectOutcome::Delivered,
            State::Undelivered => InjectOutcome::Refused(
                "Devin did not receive this message; its claimed route was stopped before submission.".into(),
            ),
            State::Claimed if awaiting_submission(&record) && record.receipt.consumer.live(table) => {
                InjectOutcome::Accepted("Devin's bound consumer is preparing this exact message.".into())
            }
            State::Submitted if record.receipt.consumer.live(table) => {
                InjectOutcome::Accepted("Devin's bound consumer is handling this exact message.".into())
            }
            _ => InjectOutcome::InDoubt(
                "Devin's message claim has no confirmed outcome; it is not sent again.".into(),
            ),
        },
        Err(_) => InjectOutcome::InDoubt(
            "Devin's message claim could not be verified; it is not sent again.".into(),
        ),
    }
}

pub(in crate::relay::devin) fn settle_hook(path: &Path) -> io::Result<()> {
    let migrated;
    let path = if !path.exists() {
        let old = path
            .parent()
            .and_then(|p| p.parent())
            .ok_or_else(|| invalid("invalid legacy hook claim"))?;
        if let Some(current) = super::super::migrated_legacy_inbox(old) {
            migrated = current.join(CLAIMED).join(
                path.file_name()
                    .ok_or_else(|| invalid("invalid legacy claim name"))?,
            );
            migrated.as_path()
        } else {
            path
        }
    } else {
        path
    };
    let directory = path
        .parent()
        .ok_or_else(|| invalid("invalid hook claim path"))?;
    if directory.file_name().and_then(|n| n.to_str()) != Some(CLAIMED) {
        return Err(invalid("not a hook claim"));
    }
    let inbox = directory
        .parent()
        .ok_or_else(|| invalid("invalid hook inbox"))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| invalid("invalid hook name"))?;
    let session = name
        .split('.')
        .next()
        .ok_or_else(|| invalid("invalid hook session"))?;
    let record = open_record(path, false).and_then(|mut f| read_record(&mut f, session, name))?;
    if !matches!(record.receipt.consumer, Consumer::Hook { .. }) {
        return Err(invalid("claim belongs to ACP"));
    }
    transition(inbox, &record.receipt, State::Submitted)?;
    transition(inbox, &record.receipt, State::Delivered)?;
    // Keep the legacy completion marker too. New readers verify the claim's
    // digest first; an older sender still recognizes the completed handoff.
    let drained = inbox.join(super::super::DRAINED_DIR);
    private_dir(&drained)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    match private_fs::private(&mut options).open(drained.join(name)) {
        Ok(file) => file.sync_all()?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    super::super::prune_drained(&drained);
    private_fs::sync_dir(&drained)
}
