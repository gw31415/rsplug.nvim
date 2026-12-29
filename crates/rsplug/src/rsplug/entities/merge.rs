//! Pure merge planning for loaded plugins.
//!
//! Ordering, compatibility probing, and fixed-point group construction live
//! here so publication/copy code only consumes a deterministic plan.

use super::*;

pub(super) struct MergePlanner;

impl MergePlanner {
    pub(super) fn plan(plugs: &mut BinaryHeap<LoadedPlugin>) {
        let mut items = Vec::with_capacity(plugs.len());
        while let Some(plug) = plugs.pop() {
            items.push(MergeEntry {
                key: MergeSortKey::new(&plug),
                plugin: plug,
            });
        }
        items.sort_by(|left, right| left.key.cmp(&right.key));

        let mut groups: Vec<Option<MergeEntry>> = Vec::with_capacity(items.len());
        let mut candidates = BTreeSet::<(MergeSortKey, usize)>::new();
        for mut item in items {
            // Items arrive in LazyType order and a merge never changes it.
            // Disabled user plugins still belong in the output, never in a probe.
            if item.plugin.merge_enabled || item.plugin.is_lazy_registration {
                if candidates
                    .first()
                    .is_some_and(|(key, _)| key.lazy_type != item.key.lazy_type)
                {
                    candidates.clear();
                }
                loop {
                    let mut consumed = None;
                    for (key, index) in &candidates {
                        let index = *index;
                        if key.is_lazy_registration != item.key.is_lazy_registration {
                            continue;
                        }
                        crate::rsplug::perf::incr(crate::rsplug::perf::PerfOp::MergeAttempt);
                        let mut candidate = groups[index].take().expect("live merge candidate");
                        let (left, rest) = candidate.plugin + item.plugin;
                        if let Some(right) = rest {
                            // A failed probe changes neither key. Leave the tree intact.
                            candidate.plugin = left;
                            groups[index] = Some(candidate);
                            item.plugin = right;
                        } else {
                            consumed = Some((candidate.key, index));
                            item.key = MergeSortKey::new(&left);
                            item.plugin = left;
                            break;
                        }
                    }
                    let Some(consumed) = consumed else { break };
                    candidates.remove(&consumed);
                }
                candidates.insert((item.key.clone(), groups.len()));
            }
            groups.push(Some(item));
        }

        // Stable sorting preserves the old insertion-index tie break, including
        // groups that acquired a new key after one or more successful merges.
        let mut result: Vec<_> = groups.into_iter().flatten().collect();
        result.sort_by(|a, b| a.key.cmp(&b.key));
        plugs.extend(result.into_iter().map(|entry| entry.plugin));
    }
}

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
struct MergeSortKey {
    lazy_type: LazyType,
    order: usize,
    is_lazy_registration: bool,
    plugin_id: PluginID,
}

impl MergeSortKey {
    fn new(plugin: &LoadedPlugin) -> Self {
        Self {
            lazy_type: plugin.lazy_type.clone(),
            order: plugin.order,
            is_lazy_registration: plugin.is_lazy_registration,
            plugin_id: plugin.plugin_id(),
        }
    }
}

struct MergeEntry {
    plugin: LoadedPlugin,
    key: MergeSortKey,
}
