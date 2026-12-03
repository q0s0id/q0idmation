//! Local undo steps derived from the same gesture boundaries as offline undo.
use crate::state::{room_patch_bytes, History, HISTORY_BUDGET, HISTORY_CAP};
use q0online::{IdRemap, ProjectPatch, RoomEvent};
use q0s_format::v2::ProjectV2;

struct Step {
    patch: ProjectPatch,
    bytes: usize,
    replaced: bool,
}

#[derive(Default)]
pub(super) struct PersonalHistory {
    undo: Vec<Step>,
    redo: Vec<Step>,
}

impl PersonalHistory {
    pub fn record(&mut self, history: &mut History, project: &ProjectV2) {
        if !history.can_undo() {
            return;
        }
        let steps = history.take_room_steps(project);
        if steps.is_empty() {
            return;
        }
        self.redo.clear();
        self.undo.extend(steps.into_iter().map(|patch| Step {
            bytes: room_patch_bytes(&patch),
            patch,
            replaced: false,
        }));
        let mut bytes: usize = self.undo.iter().map(|step| step.bytes).sum();
        while self.undo.len() > 1 && (self.undo.len() > HISTORY_CAP || bytes > HISTORY_BUDGET) {
            bytes = bytes.saturating_sub(self.undo.remove(0).bytes);
        }
    }

    pub fn observe(&mut self, event: &RoomEvent, remaps: &[IdRemap], own: Option<&str>) {
        for &remap in remaps {
            let key = remap.old_key();
            // A reused id may occur in older steps. Only rewrite the branch
            // from this local object's creation through the current cursor.
            let created = self.undo.iter().rposition(|step| {
                !step.replaced
                    && step.patch.changes.iter().any(|change| {
                        change.key == key && change.before.is_some() && change.after.is_none()
                    })
            });
            if let Some(index) = created {
                for step in self.undo[index..].iter_mut().chain(&mut self.redo) {
                    remap.apply_to_patch(&mut step.patch);
                }
            }
        }
        if Some(event.operation_id.as_str()) != own {
            // An identifier can be reused for a different object which looks
            // identical. A value comparison alone cannot make undo safe then.
            for step in self.undo.iter_mut().chain(&mut self.redo) {
                step.replaced |= step.patch.changes.iter().any(|change| {
                    event.generations.iter().any(|generation| {
                        generation.key == change.key && generation.before != generation.after
                    }) || event.patch.changes.iter().any(|remote| {
                        remote.key == change.key
                            && remote.before.is_some() != remote.after.is_some()
                    })
                });
            }
        }
    }

    pub fn apply(&mut self, project: &ProjectV2, redo: bool) -> Result<Option<ProjectV2>, String> {
        let (from, to) = if redo {
            (&mut self.redo, &mut self.undo)
        } else {
            (&mut self.undo, &mut self.redo)
        };
        let Some(step) = from.pop() else {
            return Ok(None);
        };
        if step.replaced {
            return Err("this history step was skipped because someone replaced its target".into());
        }
        let next = q0online::apply_personal_history(project, &step.patch)
            .map_err(|error| format!("this history step was skipped: {error}"))?;
        let reverse = ProjectPatch::diff(&next, project).map_err(|error| error.to_string())?;
        if reverse.is_empty() {
            return Ok(None);
        }
        to.push(Step {
            bytes: room_patch_bytes(&reverse),
            patch: reverse,
            ..step
        });
        Ok(Some(next))
    }
}
