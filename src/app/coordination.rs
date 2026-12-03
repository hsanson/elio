use super::App;
use crate::{
    background_jobs::job_results::{PasteBuild, TrashBuild},
    coordination::{
        client::{Client, Notice},
        path::NativePath,
        protocol::{
            Capability, Hello, OperationId, OperationKind, OriginId, PreflightVerdict, Proposal,
            ProposalTarget, Reconciliation, ReconciliationReason, RequestId, TerminalOutcome,
            TerminalStatus, VerifiedEvent, VerifiedItem, WireMessage,
        },
    },
    file_browser::{DirectoryHistoryMode, DirectoryLoadCompletion, PendingDirectoryLoad},
    file_operations::{ClipOp, PasteRequest, RenameOp, RenamePlan, TrashOverlay},
};
use anyhow::Result;
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
const UNPROTECTED_WARNING: &str = "Coordination unavailable; other applications were not checked";

pub(crate) enum PendingMutation {
    Rename { plan: RenamePlan, duplicate: bool },
    BulkRename { plan: Vec<RenameOp>, editor: bool },
    Paste(PasteRequest),
    Trash(TrashOverlay),
}

#[derive(Clone)]
struct OperationRef {
    operation_id: OperationId,
    request_id: RequestId,
    operation: OperationKind,
    target_count: usize,
}

struct Pending {
    reference: OperationRef,
    mutation: PendingMutation,
    expires: Instant,
}

pub(crate) struct CoordinationState {
    client: Client,
    ready: bool,
    origin_id: OriginId,
    next_id: u64,
    sequence: u64,
    pending: Option<Pending>,
    paste_jobs: HashMap<u64, OperationRef>,
    trash_jobs: HashMap<u64, OperationRef>,
    seen: HashMap<OriginId, (u64, crate::coordination::protocol::EventId)>,
    pending_reconciliation: VecDeque<OperationId>,
    pending_terminals: VecDeque<TerminalOutcome>,
}

impl App {
    pub(crate) fn enable_coordination(&mut self) {
        let origin_id = OriginId::new(format!(
            "elio-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        self.coordination = Some(CoordinationState {
            client: Client::new(Hello {
                client_name: "elio".to_string(),
                capabilities: [Capability::Events].into_iter().collect(),
            }),
            ready: false,
            origin_id,
            next_id: 0,
            sequence: 0,
            pending: None,
            paste_jobs: HashMap::new(),
            trash_jobs: HashMap::new(),
            seen: HashMap::new(),
            pending_reconciliation: VecDeque::new(),
            pending_terminals: VecDeque::new(),
        });
    }

    pub(crate) fn coordination_pending(&self) -> bool {
        self.coordination
            .as_ref()
            .is_some_and(|state| state.pending.is_some())
    }

    pub(crate) fn begin_cut_or_copy_paste(&mut self, request: PasteRequest) -> Result<()> {
        if request.op != ClipOp::Cut {
            return self.execute_coordinated(PendingMutation::Paste(request), None);
        }
        let mut targets = Vec::new();
        for (source, destination) in request.paths.iter().zip(
            request
                .planned_destinations
                .as_ref()
                .expect("cut destinations were planned"),
        ) {
            let Some(destination) = destination else {
                continue;
            };
            let subtree = match std::fs::symlink_metadata(source) {
                Ok(metadata) => metadata.file_type().is_dir(),
                Err(error) => {
                    self.file_operations.abort_paste_preflight(&request);
                    self.status = format!(
                        "Could not check {} before moving: {error}",
                        source.display()
                    );
                    return Ok(());
                }
            };
            targets.push((source.clone(), Some(destination.clone()), subtree));
        }
        self.begin_coordinated(
            OperationKind::Move,
            targets,
            PendingMutation::Paste(request),
        )
    }

    pub(crate) fn begin_coordinated(
        &mut self,
        operation: OperationKind,
        targets: Vec<(PathBuf, Option<PathBuf>, bool)>,
        mutation: PendingMutation,
    ) -> Result<()> {
        if self.coordination_pending() {
            self.restore_unstarted(mutation);
            self.status = "Waiting for another application's safety check".to_string();
            return Ok(());
        }
        let Some(state) = self.coordination.as_mut() else {
            return self.execute_coordinated(mutation, None);
        };
        if !state.ready {
            self.execute_coordinated(mutation, None)?;
            self.status = UNPROTECTED_WARNING.into();
            return Ok(());
        }
        let mut planned = Vec::with_capacity(targets.len());
        for (source, destination, subtree) in targets {
            let source = NativePath::new(source);
            let destination = destination.map(NativePath::new).transpose();
            match (source, destination) {
                (Ok(source), Ok(proposed_destination)) => planned.push(ProposalTarget {
                    source,
                    proposed_destination,
                    subtree,
                }),
                _ => {
                    self.restore_unstarted(mutation);
                    self.status =
                        "Operation cancelled: coordination requires absolute native paths".into();
                    return Ok(());
                }
            }
        }
        if planned.is_empty() {
            return self.execute_coordinated(mutation, None);
        }
        let target_count = match &mutation {
            PendingMutation::Rename { .. } => 1,
            PendingMutation::BulkRename { plan, .. } => plan.len(),
            PendingMutation::Paste(request) => request.paths.len(),
            PendingMutation::Trash(overlay) => overlay.targets.len(),
        };
        let state = self
            .coordination
            .as_mut()
            .expect("coordination state was checked");
        state.next_id += 1;
        let reference = OperationRef {
            operation_id: OperationId::new(format!("{}-{}", state.origin_id.0, state.next_id)),
            request_id: RequestId::new(format!("{}-{}", state.origin_id.0, state.next_id)),
            operation,
            target_count,
        };
        let timeout = crate::config::preflight_timeout();
        let proposal = Proposal {
            origin_id: state.origin_id.clone(),
            operation_id: reference.operation_id.clone(),
            request_id: reference.request_id.clone(),
            operation,
            targets: planned,
            deadline_ms: timeout.as_millis() as u64,
        };
        if !state.client.send(WireMessage::Proposal(proposal)) {
            state.ready = false;
            self.restore_unstarted(mutation);
            self.status =
                "Operation cancelled: coordination connection is overloaded or lost".into();
            return Ok(());
        }
        state.pending = Some(Pending {
            reference,
            mutation,
            expires: Instant::now() + timeout + Duration::from_millis(150),
        });
        self.status = "Checking other applications…".into();
        Ok(())
    }

    pub(crate) fn process_coordination_notifications(&mut self) -> bool {
        let mut changed = false;
        while let Some(notice) = self
            .coordination
            .as_ref()
            .and_then(|state| state.client.try_recv())
        {
            changed = true;
            match notice {
                Notice::Ready(ready) => {
                    if let Some(state) = self.coordination.as_mut() {
                        state.ready = true;
                    }
                    if ready.reconciliation_required {
                        self.reconcile_coordination(&[]);
                    }
                }
                Notice::PreflightResult(result) => {
                    let pending = self.coordination.as_mut().and_then(|state| {
                        if state.pending.as_ref().is_some_and(|pending| {
                            pending.reference.request_id == result.request_id
                        }) {
                            state.pending.take()
                        } else {
                            None
                        }
                    });
                    if let Some(pending) = pending {
                        match result.verdict {
                            PreflightVerdict::Safe | PreflightVerdict::NoParticipants => {
                                if let Err(error) = self
                                    .execute_coordinated(pending.mutation, Some(pending.reference))
                                {
                                    self.status = format!("Operation failed: {error}");
                                }
                            }
                            verdict => self.abort_coordinated(pending, verdict),
                        }
                    }
                }
                Notice::VerifiedEvent(event) => self.apply_coordination_event(event),
                Notice::Reconciliation(reconciliation) => {
                    self.reconcile_coordination(&reconciliation.roots)
                }
                Notice::Disconnected(_) => {
                    if let Some(state) = self.coordination.as_mut() {
                        state.ready = false;
                    }
                    if let Some(pending) = self
                        .coordination
                        .as_mut()
                        .and_then(|state| state.pending.take())
                    {
                        self.abort_coordinated(
                            pending,
                            PreflightVerdict::TimedOut {
                                connection_id: crate::coordination::protocol::ConnectionId::new(
                                    "broker",
                                ),
                            },
                        );
                    }
                    if let Some(state) = self.coordination.as_mut() {
                        state.pending_reconciliation.clear();
                        state.pending_terminals.clear();
                    }
                    self.reconcile_coordination(&[]);
                }
                Notice::Error(error) => {
                    if let Some(pending) = self.coordination.as_mut().and_then(|state| {
                        if error.request_id.as_ref().is_some_and(|id| {
                            state
                                .pending
                                .as_ref()
                                .is_some_and(|pending| pending.reference.request_id == *id)
                        }) {
                            state.pending.take()
                        } else {
                            None
                        }
                    }) {
                        self.abort_coordinated(
                            pending,
                            PreflightVerdict::TimedOut {
                                connection_id: crate::coordination::protocol::ConnectionId::new(
                                    "broker",
                                ),
                            },
                        );
                    } else {
                        self.status = format!("Coordination: {}", error.message);
                    }
                }
                Notice::Proposal(_) | Notice::TerminalOutcome(_) => {}
            }
        }
        let expired = self
            .coordination
            .as_ref()
            .and_then(|state| state.pending.as_ref())
            .is_some_and(|pending| Instant::now() >= pending.expires);
        if expired
            && let Some(pending) = self
                .coordination
                .as_mut()
                .and_then(|state| state.pending.take())
        {
            self.abort_coordinated(
                pending,
                PreflightVerdict::TimedOut {
                    connection_id: crate::coordination::protocol::ConnectionId::new("broker"),
                },
            );
            changed = true;
        }
        self.flush_coordination_outcomes();
        changed
    }

    fn abort_coordinated(&mut self, pending: Pending, verdict: PreflightVerdict) {
        let reason = match verdict {
            PreflightVerdict::Unsafe { path, reason, .. } => {
                format!("{}: {reason}", path.as_path().display())
            }
            PreflightVerdict::UnableToCheck { reason, .. } => format!("unable to check: {reason}"),
            PreflightVerdict::TimedOut { .. } => {
                "safety check timed out or broker disconnected".into()
            }
            PreflightVerdict::PeerDisconnected { .. } => "another application disconnected".into(),
            PreflightVerdict::Safe | PreflightVerdict::NoParticipants => unreachable!(),
        };
        self.restore_unstarted(pending.mutation);
        self.terminal(
            &pending.reference,
            TerminalStatus::Aborted,
            Some(reason.clone()),
        );
        self.status = format!("Operation cancelled: {reason}");
    }

    fn restore_unstarted(&mut self, mutation: PendingMutation) {
        match mutation {
            PendingMutation::Paste(request) => self.file_operations.abort_paste_preflight(&request),
            PendingMutation::Trash(overlay) => self.file_operations.restore_trash_overlay(overlay),
            PendingMutation::Rename { .. } | PendingMutation::BulkRename { .. } => {}
        }
    }
    fn status_after_unprotected_operation(&self, status: String) -> String {
        if self.coordination.as_ref().is_some_and(|state| !state.ready) {
            format!("{status}; {UNPROTECTED_WARNING}")
        } else {
            status
        }
    }

    fn execute_coordinated(
        &mut self,
        mutation: PendingMutation,
        reference: Option<OperationRef>,
    ) -> Result<()> {
        match mutation {
            PendingMutation::Rename { plan, duplicate } => {
                let Some(completion) = self.file_operations.apply_rename_plan(&plan) else {
                    if let Some(reference) = reference.as_ref() {
                        let reason = self.file_operations.rename_error().map(str::to_owned);
                        self.terminal(reference, TerminalStatus::Failed, reason);
                    }
                    return Ok(());
                };
                if let Some(reference) = reference.as_ref() {
                    self.verified(
                        reference,
                        VerifiedItem::Rename {
                            source: NativePath::new(plan.source.clone())?,
                            actual_destination: NativePath::new(plan.destination.clone())?,
                            subtree: plan.affects_subtree,
                        },
                    );
                    self.terminal(reference, TerminalStatus::Committed, None);
                }
                let status = self.status_after_unprotected_operation(completion.status);
                if duplicate {
                    self.apply_duplicate_rename_pairs(vec![(plan.source, plan.destination)]);
                    self.status = status;
                } else {
                    let cwd = self.file_browser.cwd.clone();
                    self.queue_directory_load(PendingDirectoryLoad {
                        token: 0,
                        target_cwd: cwd.clone(),
                        previous_cwd: cwd,
                        previous_selected_path: None,
                        previous_selection_name: None,
                        reselect_path: Some(completion.new_path),
                        history_mode: DirectoryHistoryMode::None,
                        refresh_search: false,
                        completion: DirectoryLoadCompletion::Status(status),
                    })?;
                }
            }
            PendingMutation::BulkRename { plan, editor } => {
                let result = if editor {
                    self.file_operations.apply_prepared_editor_rename(&plan)
                } else {
                    self.file_operations.apply_prepared_bulk_rename(&plan)
                };
                match result {
                    Ok(completion) => {
                        if let Some(reference) = reference.as_ref() {
                            for op in &completion.settled_renames {
                                self.verified(
                                    reference,
                                    VerifiedItem::Rename {
                                        source: NativePath::new(op.source.clone())?,
                                        actual_destination: NativePath::new(
                                            op.destination.clone(),
                                        )?,
                                        subtree: op.affects_subtree,
                                    },
                                );
                            }
                            self.terminal(reference, TerminalStatus::Committed, None);
                        }
                        let mut completion = completion;
                        completion.status =
                            self.status_after_unprotected_operation(completion.status);
                        self.apply_bulk_rename_completion(completion)?;
                    }
                    Err(failure) => {
                        if let Some(reference) = reference.as_ref() {
                            if !failure.reconciliation_roots.is_empty() {
                                self.uncertain(reference, &failure.reconciliation_roots);
                            }
                            self.terminal(
                                reference,
                                if failure.reconciliation_roots.is_empty() {
                                    TerminalStatus::Failed
                                } else {
                                    TerminalStatus::Uncertain
                                },
                                Some(failure.status.clone()),
                            );
                        }
                        self.status = failure.status;
                    }
                }
            }
            PendingMutation::Paste(request) => {
                if self.job_scheduler.submit_paste(request.clone()) {
                    if let Some(reference) = reference {
                        self.coordination
                            .as_mut()
                            .expect("preflight state exists")
                            .paste_jobs
                            .insert(request.token, reference);
                    }
                } else {
                    self.file_operations.abort_paste_preflight(&request);
                    if let Some(reference) = reference.as_ref() {
                        self.terminal(
                            reference,
                            TerminalStatus::Failed,
                            Some("paste worker unavailable".into()),
                        );
                    }
                    self.status = "Paste worker unavailable".into();
                }
            }
            PendingMutation::Trash(overlay) => {
                let target_paths = overlay
                    .targets
                    .iter()
                    .map(|target| target.path.clone())
                    .collect::<Vec<_>>();
                let source_cwd = match self.queue_directory_escape_for_paths(&target_paths) {
                    Ok(path) => path,
                    Err(error) => {
                        self.file_operations.restore_trash_overlay(overlay);
                        if let Some(reference) = reference.as_ref() {
                            self.terminal(
                                reference,
                                TerminalStatus::Failed,
                                Some(error.to_string()),
                            );
                        }
                        return Err(error);
                    }
                };
                self.file_browser.selected_paths.clear();
                let selected = self.file_browser.selected;
                let next_selection = self
                    .file_browser
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| !target_paths.contains(&entry.path))
                    .find(|(index, _)| *index >= selected)
                    .or_else(|| {
                        self.file_browser
                            .entries
                            .iter()
                            .enumerate()
                            .rfind(|(_, entry)| !target_paths.contains(&entry.path))
                    })
                    .map(|(_, entry)| entry.path.clone());
                #[cfg(unix)]
                if !overlay.permanent
                    && crate::file_operations::likely_cross_device_trash(&overlay.targets)
                {
                    self.status = "Copying to trash…".into();
                }
                let saved_overlay = overlay.clone();
                let request = self.file_operations.start_trash(
                    overlay,
                    source_cwd,
                    next_selection,
                    self.duplicate_finder.session.is_some(),
                );
                if self.job_scheduler.submit_trash(request.clone()) {
                    if let Some(reference) = reference {
                        self.coordination
                            .as_mut()
                            .expect("preflight state exists")
                            .trash_jobs
                            .insert(request.token, reference);
                    }
                } else {
                    self.file_operations.finish_trash_job(0);
                    self.file_operations.restore_trash_overlay(saved_overlay);
                    if let Some(reference) = reference.as_ref() {
                        self.terminal(
                            reference,
                            TerminalStatus::Failed,
                            Some("trash worker unavailable".into()),
                        );
                    }
                    self.status = "Trash worker unavailable".into();
                }
            }
        }
        Ok(())
    }

    pub(crate) fn coordinated_paste_result(&mut self, build: &PasteBuild) {
        if !build.done {
            return;
        }
        let reference = self
            .coordination
            .as_mut()
            .and_then(|state| state.paste_jobs.remove(&build.token));
        let Some(reference) = reference else {
            return;
        };
        for committed in &build.committed {
            if let (Ok(source), Ok(actual_destination)) = (
                NativePath::new(committed.source.clone()),
                NativePath::new(committed.destination.clone()),
            ) {
                self.verified(
                    &reference,
                    VerifiedItem::Move {
                        source,
                        actual_destination,
                        subtree: committed.subtree,
                    },
                );
            }
        }
        if !build.uncertain_roots.is_empty() {
            self.uncertain(&reference, &build.uncertain_roots);
        }
        self.terminal(
            &reference,
            completion_status(
                build.committed.len(),
                reference.target_count,
                !build.uncertain_roots.is_empty(),
                build.stopped_early,
            ),
            build.status.clone(),
        );
    }

    pub(crate) fn coordinated_trash_result(&mut self, build: &TrashBuild) {
        if !build.done {
            return;
        }
        let reference = self
            .coordination
            .as_mut()
            .and_then(|state| state.trash_jobs.remove(&build.token));
        let Some(reference) = reference else {
            return;
        };
        for committed in &build.committed {
            if let Ok(source) = NativePath::new(committed.source.clone()) {
                let item = if reference.operation == OperationKind::PermanentDelete {
                    VerifiedItem::PermanentDelete {
                        source,
                        subtree: committed.subtree,
                    }
                } else {
                    VerifiedItem::Trash {
                        source,
                        actual_destination: committed
                            .destination
                            .as_ref()
                            .and_then(|destination| NativePath::new(destination.clone()).ok()),
                        subtree: committed.subtree,
                    }
                };
                self.verified(&reference, item);
            }
        }
        if !build.uncertain_roots.is_empty() {
            self.uncertain(&reference, &build.uncertain_roots);
        }
        self.terminal(
            &reference,
            completion_status(
                build.committed.len(),
                reference.target_count,
                !build.uncertain_roots.is_empty(),
                build.stopped_early,
            ),
            build.status.clone(),
        );
    }

    fn terminal(
        &mut self,
        reference: &OperationRef,
        status: TerminalStatus,
        reason: Option<String>,
    ) {
        if let Some(state) = self.coordination.as_mut() {
            state.pending_terminals.push_back(TerminalOutcome {
                origin_id: state.origin_id.clone(),
                operation_id: reference.operation_id.clone(),
                request_id: reference.request_id.clone(),
                status,
                reason,
            });
        }
    }

    fn verified(&mut self, reference: &OperationRef, item: VerifiedItem) {
        if let Some(state) = self.coordination.as_mut() {
            state.sequence += 1;
            let event_id = crate::coordination::protocol::EventId::new(format!(
                "{}-{}",
                state.origin_id.0, state.sequence
            ));
            if !state.client.send(WireMessage::VerifiedEvent(VerifiedEvent {
                origin_id: state.origin_id.clone(),
                operation_id: reference.operation_id.clone(),
                event_id,
                sequence: state.sequence,
                item,
            })) && !state
                .pending_reconciliation
                .contains(&reference.operation_id)
            {
                state
                    .pending_reconciliation
                    .push_back(reference.operation_id.clone());
            }
        }
    }

    fn uncertain(&mut self, reference: &OperationRef, roots: &[PathBuf]) {
        if let Some(state) = self.coordination.as_mut() {
            let converted = roots
                .iter()
                .cloned()
                .map(NativePath::new)
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap_or_default();
            if !state
                .client
                .send(WireMessage::Reconciliation(Reconciliation {
                    reason: ReconciliationReason::UncertainOutcome {
                        origin_id: state.origin_id.clone(),
                        operation_id: reference.operation_id.clone(),
                    },
                    roots: converted,
                }))
                && !state
                    .pending_reconciliation
                    .contains(&reference.operation_id)
            {
                state
                    .pending_reconciliation
                    .push_back(reference.operation_id.clone());
            }
        }
    }

    fn flush_coordination_outcomes(&mut self) {
        let Some(state) = self.coordination.as_mut().filter(|state| state.ready) else {
            return;
        };
        while let Some(operation_id) = state.pending_reconciliation.front() {
            if !state
                .client
                .send(WireMessage::Reconciliation(Reconciliation {
                    reason: ReconciliationReason::UncertainOutcome {
                        origin_id: state.origin_id.clone(),
                        operation_id: operation_id.clone(),
                    },
                    roots: Vec::new(),
                }))
            {
                return;
            }
            state.pending_reconciliation.pop_front();
        }
        while let Some(outcome) = state.pending_terminals.front() {
            if !state
                .client
                .send(WireMessage::TerminalOutcome(outcome.clone()))
            {
                return;
            }
            state.pending_terminals.pop_front();
        }
    }

    fn apply_coordination_event(&mut self, event: VerifiedEvent) {
        let (duplicate, reconcile) = {
            let Some(state) = self.coordination.as_mut() else {
                return;
            };
            if event.origin_id == state.origin_id {
                return;
            }
            let overflow = state.seen.len() >= 1024 && !state.seen.contains_key(&event.origin_id);
            if overflow {
                state.seen.clear();
            }
            let previous = state.seen.get(&event.origin_id);
            let duplicate = previous
                .is_some_and(|(sequence, id)| *sequence == event.sequence && *id == event.event_id);
            let invalid = previous.is_some_and(|(sequence, id)| {
                !duplicate
                    && (event.sequence != sequence.saturating_add(1) || *id == event.event_id)
            });
            if !duplicate {
                state.seen.insert(
                    event.origin_id.clone(),
                    (event.sequence, event.event_id.clone()),
                );
            }
            (duplicate, overflow || invalid)
        };
        if duplicate {
            return;
        }
        if reconcile {
            self.reconcile_coordination(&[]);
            return;
        }
        let (source, destination, subtree, follow_destination) = match &event.item {
            VerifiedItem::Rename {
                source,
                actual_destination,
                subtree,
            }
            | VerifiedItem::Move {
                source,
                actual_destination,
                subtree,
            } => (
                source.as_path(),
                Some(actual_destination.as_path()),
                *subtree,
                true,
            ),
            VerifiedItem::Trash {
                source,
                actual_destination,
                subtree,
            } => (
                source.as_path(),
                actual_destination.as_ref().map(NativePath::as_path),
                *subtree,
                false,
            ),
            VerifiedItem::PermanentDelete { source, subtree } => {
                (source.as_path(), None, *subtree, false)
            }
        };
        let navigation_destination = if follow_destination {
            destination
        } else {
            None
        };
        self.tabs
            .apply_coordination_change(source, navigation_destination, subtree);
        let cwd = self.file_browser.cwd.clone();
        if subtree && cwd.starts_with(source) {
            let target = navigation_destination
                .and_then(|path| {
                    cwd.strip_prefix(source)
                        .ok()
                        .map(|relative| path.join(relative))
                })
                .filter(|path| path.is_dir())
                .or_else(|| source.parent().map(Path::to_path_buf));
            if let Some(target) = target {
                let _ = self.queue_directory_load(PendingDirectoryLoad {
                    token: 0,
                    target_cwd: target,
                    previous_cwd: cwd.clone(),
                    previous_selected_path: None,
                    previous_selection_name: None,
                    reselect_path: None,
                    history_mode: DirectoryHistoryMode::None,
                    refresh_search: true,
                    completion: DirectoryLoadCompletion::Keep,
                });
            }
        } else if source.parent() == Some(cwd.as_path())
            || destination.and_then(Path::parent) == Some(cwd.as_path())
        {
            let _ = self.queue_directory_reload(true);
        }
    }

    fn reconcile_coordination(&mut self, roots: &[NativePath]) {
        self.tabs.invalidate_coordination(
            &roots
                .iter()
                .map(|root| root.as_path().to_path_buf())
                .collect::<Vec<_>>(),
        );
        let cwd = &self.file_browser.cwd;
        if roots.is_empty()
            || roots.iter().any(|root| {
                let path = root.as_path();
                cwd.starts_with(path)
                    || path.starts_with(cwd)
                    || path.parent() == Some(cwd.as_path())
            })
        {
            let _ = self.queue_directory_reload(true);
        }
    }
}

fn completion_status(
    committed: usize,
    total: usize,
    uncertain: bool,
    stopped_early: bool,
) -> TerminalStatus {
    if uncertain {
        TerminalStatus::Uncertain
    } else if committed == 0 && stopped_early {
        TerminalStatus::Aborted
    } else if committed == total {
        TerminalStatus::Committed
    } else if committed > 0 {
        TerminalStatus::Partial
    } else {
        TerminalStatus::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_reports_aborted_without_claiming_a_commit() {
        assert_eq!(
            completion_status(0, 2, false, true),
            TerminalStatus::Aborted
        );
        assert_eq!(
            completion_status(1, 2, false, true),
            TerminalStatus::Partial
        );
        assert_eq!(
            completion_status(0, 2, true, true),
            TerminalStatus::Uncertain
        );
    }
}
