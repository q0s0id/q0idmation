//! Optional sparse representation for a change to an existing room resource.
//! Both peers already have the base. The digest makes a bad base a recoverable
//! protocol error, and expansion produces the same conditional patch as v1.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};

const MIN_SHARED_BYTES: usize = 4 * 1024;
const MAX_INSERT_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WirePatch {
    Full(ProjectPatch),
    Compact { delta: Vec<WireChange> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum WireChange {
    Full {
        change: Box<Change>,
    },
    Splice {
        key: ResourceKey,
        digest: String,
        prefix: usize,
        suffix: usize,
        insert: String,
    },
}

pub type WireEvent = RoomEvent<WirePatch>;

impl From<RoomEvent> for WireEvent {
    fn from(event: RoomEvent) -> Self {
        event.map_patch(WirePatch::Full)
    }
}

impl From<ProjectPatch> for WirePatch {
    fn from(patch: ProjectPatch) -> Self {
        Self::Full(patch)
    }
}

impl WirePatch {
    pub fn is_compact(&self) -> bool {
        matches!(self, Self::Compact { .. })
    }

    pub fn encode(patch: ProjectPatch) -> Self {
        let splices = patch.changes.iter().map(splice).collect::<Vec<_>>();
        if !splices.iter().any(Option::is_some) {
            return Self::Full(patch);
        }
        Self::Compact {
            delta: patch
                .changes
                .into_iter()
                .zip(splices)
                .map(|(change, splice)| {
                    splice.unwrap_or_else(|| WireChange::Full {
                        change: Box::new(change),
                    })
                })
                .collect(),
        }
    }

    pub fn resolve(self, project: &ProjectV2) -> Result<ProjectPatch> {
        match self {
            Self::Full(patch) => Ok(patch),
            Self::Compact { delta } => {
                let base = resource_refs(project);
                expand(delta, |key| base.get(key).map(ResourceRef::to_value))
            }
        }
    }
}

impl WireEvent {
    pub fn resolve(mut self, project: &ProjectV2) -> Result<RoomEvent> {
        let wire = std::mem::replace(&mut self.patch, ProjectPatch::default().into());
        let patch = wire.resolve(project)?;
        Ok(self.map_patch(|_| patch))
    }
}

fn splice(change: &Change) -> Option<WireChange> {
    // These records serialize deterministically. Runtime maps use nondeterministic
    // pair arrays, so they keep the ordinary wire representation.
    let supported = matches!(
        &change.before,
        Some(
            ResourceValue::Layer(_)
                | ResourceValue::Meta(_)
                | ResourceValue::Q0rg(_)
                | ResourceValue::AudioClips(_)
        ) | Some(ResourceValue::Asset(AssetRecord {
            asset: Asset::Vector(_) | Asset::Bitmap(_) | Asset::Q0v(_),
            ..
        }))
    );
    if !supported {
        return None;
    }
    let before = serde_json::to_vec(change.before.as_ref()?).ok()?;
    let after = serde_json::to_vec(change.after.as_ref()?).ok()?;
    if before.len().min(after.len()) < MIN_SHARED_BYTES {
        return None;
    }
    let prefix = before
        .iter()
        .zip(&after)
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = before[prefix..]
        .iter()
        .rev()
        .zip(after[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let insert = &after[prefix..after.len() - suffix];
    // Use a splice for a meaningfully smaller edit. Large unrelated changes and
    // project imports retain the existing deflated resource representation.
    if prefix + suffix < MIN_SHARED_BYTES
        || insert.len() > MAX_INSERT_BYTES
        || insert.len() > (prefix + suffix) / 8
    {
        return None;
    }
    Some(WireChange::Splice {
        key: change.key.clone(),
        digest: STANDARD.encode(Sha256::digest(&before)),
        prefix,
        suffix,
        insert: STANDARD.encode(insert),
    })
}

pub(super) fn expand(
    delta: Vec<WireChange>,
    mut value_at_base: impl FnMut(&ResourceKey) -> Option<ResourceValue>,
) -> Result<ProjectPatch> {
    if delta.len() > MAX_PATCH_CHANGES {
        return Err(error(
            ErrorCode::TooLarge,
            "operation changes too many resources",
        ));
    }
    fn bad_base() -> OnlineError {
        error(ErrorCode::Conflict, "compact edit base did not match")
    }
    let mut keys = BTreeSet::new();
    let mut expanded = 0u64;
    let changes = delta
        .into_iter()
        .map(|change| {
            let key = match &change {
                WireChange::Full { change } => &change.key,
                WireChange::Splice { key, .. } => key,
            };
            if !keys.insert(key.clone()) {
                return Err(error(
                    ErrorCode::InvalidRequest,
                    "operation repeats a resource",
                ));
            }
            match change {
                WireChange::Full { change } => Ok(*change),
                WireChange::Splice {
                    key,
                    digest,
                    prefix,
                    suffix,
                    insert,
                } => {
                    let before = value_at_base(&key).ok_or_else(bad_base)?;
                    let data = serde_json::to_vec(&before).map_err(|_| bad_base())?;
                    if prefix
                        .checked_add(suffix)
                        .is_none_or(|shared| shared > data.len())
                        || insert.len() > MAX_INSERT_BYTES.div_ceil(3) * 4
                        || digest != STANDARD.encode(Sha256::digest(&data))
                    {
                        return Err(bad_base());
                    }
                    let insert = STANDARD.decode(insert).map_err(|_| bad_base())?;
                    if insert.len() > MAX_INSERT_BYTES {
                        return Err(bad_base());
                    }
                    expanded = expanded
                        .saturating_add((data.len() + prefix + suffix + insert.len()) as u64);
                    if expanded > wire::MAX_UNPACKED_BYTES {
                        return Err(error(
                            ErrorCode::TooLarge,
                            "compact edit exceeds the decoded size limit",
                        ));
                    }
                    let mut after = Vec::with_capacity(prefix + suffix + insert.len());
                    after.extend_from_slice(&data[..prefix]);
                    after.extend_from_slice(&insert);
                    after.extend_from_slice(&data[data.len() - suffix..]);
                    let after = serde_json::from_slice(&after).map_err(|_| bad_base())?;
                    Ok(Change {
                        key,
                        before: Some(before),
                        after: Some(after),
                    })
                }
            }
        })
        .collect::<Result<_>>()?;
    Ok(ProjectPatch { changes })
}
