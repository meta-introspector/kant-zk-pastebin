//! The office's plugins. One per source, each named by what it is evidence for.

pub mod git;
pub mod nora;
pub mod pipelight;
pub mod plan;
pub mod plocate;
pub mod rgit;
pub mod systemd;

use crate::plugin::Plugin;

/// Every plugin, in the order the office shows them: the policy first, then the
/// sources that could satisfy it.
pub fn all() -> Vec<Box<dyn Plugin>> {
    vec![
        Box::new(plan::Plan),
        Box::new(git::Git),
        Box::new(nora::Nora),
        Box::new(pipelight::Pipelight),
        Box::new(rgit::Rgit),
        Box::new(plocate::Plocate),
        Box::new(systemd::Systemd),
    ]
}

pub fn find(id: &str) -> Option<Box<dyn Plugin>> {
    all().into_iter().find(|plugin| plugin.id() == id)
}

pub fn ids() -> Vec<&'static str> {
    all().iter().map(|plugin| plugin.id()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_registry_is_addressable_and_unique() {
        let ids = ids();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), ids.len(), "duplicate plugin id: {ids:?}");
        for id in ids {
            assert!(find(id).is_some(), "plugin {id} is listed but not found");
        }
        assert!(find("nope").is_none());
    }

    #[test]
    fn every_plugin_names_what_it_is_evidence_for() {
        for plugin in all() {
            assert!(!plugin.title().is_empty());
            assert!(
                plugin.what().len() > 20,
                "{} has no useful description",
                plugin.id()
            );
        }
    }
}
