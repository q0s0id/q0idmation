//! CPU-heavy validation and reconciliation stay off the egui thread.
use super::*;
use std::sync::mpsc;

pub(super) struct Job {
    pub local_revision: u64,
    pub room_revision: u64,
    pub rx: mpsc::Receiver<Result<Outcome, SyncError>>,
}

#[derive(Debug)]
pub(super) enum SyncError {
    Delta(String),
    Other(String),
}
impl std::fmt::Display for SyncError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Delta(message) | Self::Other(message) => formatter.write_str(message),
        }
    }
}

pub(super) struct Outcome {
    pub events: Vec<RoomEvent>,
    pub remaps: Vec<Vec<q0online::IdRemap>>,
    pub confirmed: ProjectV2,
    pub project: ProjectV2,
    pub revision: u64,
    pub pending: Option<Pending>,
    pub patch: Option<ProjectPatch>,
    pub rejected: Option<ProjectV2>,
}

/// Fold room events into the confirmed document and carry this editor's
/// unshared work across them. Unshared work is merged, not replayed: other
/// people's strokes on the same layer, new ids they took and order changes
/// combine with yours. Only a genuine same-field clash sets work aside.
pub(super) fn calculate(
    mut confirmed: ProjectV2,
    mut project: ProjectV2,
    mut revision: u64,
    mut pending: Option<Pending>,
    events: Vec<WireEvent>,
    prepare_patch: bool,
) -> Result<Outcome, SyncError> {
    let mut rejected = None;
    let mut applied = Vec::with_capacity(events.len());
    let mut remaps = Vec::with_capacity(events.len());
    for event in events {
        if event.revision != revision + 1 {
            return Err(SyncError::Other("room event sequence has a gap".into()));
        }
        let compact = event.patch.is_compact();
        let event = event
            .resolve(&confirmed)
            .map_err(|error| SyncError::Delta(error.to_string()))?;
        let own = pending.as_ref().is_some_and(|p| p.id == event.operation_id);
        let previous = confirmed.clone();
        // the server validated this event before accepting it
        event.patch.apply_trusted(&mut confirmed).map_err(|error| {
            if compact {
                SyncError::Delta(error.to_string())
            } else {
                SyncError::Other(error.to_string())
            }
        })?;
        revision = event.revision;
        applied.push(event);
        // what this editor's document was built on before the event arrived
        let base = if own {
            pending.take().map(|p| p.sent_project).unwrap_or(previous)
        } else {
            if let Some(waiting) = &mut pending {
                // keep the in-flight edit's view current, so its acknowledgement
                // is compared against what the server will actually return
                waiting.sent_project = q0online::merge_projects_trusted(
                    &previous,
                    &waiting.sent_project,
                    &confirmed,
                    true,
                )
                .unwrap_or_else(|_| confirmed.clone());
            }
            previous
        };
        let (merged, renumbered) = if project == base {
            (confirmed.clone(), Vec::new())
        } else {
            match q0online::merge_projects_with_remaps(&base, &project, &confirmed) {
                Ok(merged) => merged,
                Err(_) => {
                    rejected = Some(project);
                    (confirmed.clone(), Vec::new())
                }
            }
        };
        project = merged;
        remaps.push(renumbered);
    }
    let patch = if prepare_patch && pending.is_none() {
        Some(if confirmed == project {
            ProjectPatch {
                changes: Vec::new(),
            }
        } else {
            ProjectPatch::diff(&confirmed, &project).map_err(|e| SyncError::Other(e.to_string()))?
        })
    } else {
        None
    };
    Ok(Outcome {
        events: applied,
        remaps,
        confirmed,
        project,
        revision,
        pending,
        patch,
        rejected,
    })
}

impl Job {
    pub fn start(
        room: &RoomSession,
        project: ProjectV2,
        local_revision: u64,
        prepare_patch: bool,
        ctx: &Context,
    ) -> Self {
        let confirmed = room.confirmed.clone();
        let pending = room.pending.clone();
        let revision = room.revision;
        let mut next = revision + 1;
        let mut events = Vec::new();
        while let Some(event) = room.events.get(&next) {
            events.push(event.clone());
            next += 1;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = calculate(confirmed, project, revision, pending, events, prepare_patch);
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        Self {
            local_revision,
            room_revision: revision,
            rx,
        }
    }
}
