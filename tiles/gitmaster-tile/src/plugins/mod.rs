//! The office's plugins. One per source, each named by what it is evidence for.
//!
//! The forge is the exception that proves the rule: rgit is decomposed into one
//! plugin per workspace member (`rbit-core`, `rbit-git`, `rbit-storage`, …), so
//! a fact about a module is a page about that module rather than a line in a
//! list about the whole workspace.

pub mod git;
pub mod nora;
pub mod pipelight;
pub mod plan;
pub mod plocate;
pub mod rbit;
pub mod rgit;
pub mod systemd;
pub mod vendormod;

use crate::plugin::Plugin;

/// Every plugin, in the order the office shows them: the policy first, then the
/// sources that could satisfy it. The rbit modules are not listed here — there
/// are thirty of them and they are reached through `/plugins/<crate>`.
pub fn all() -> Vec<Box<dyn Plugin>> {
    vec![
        Box::new(plan::Plan),
        Box::new(git::Git),
        Box::new(nora::Nora),
        Box::new(pipelight::Pipelight),
        Box::new(rgit::Rgit),
        Box::new(vendormod::Vendormod),
        Box::new(plocate::Plocate),
        Box::new(systemd::Systemd),
    ]
}

pub fn find(id: &str) -> Option<Box<dyn Plugin>> {
    if let Some(plugin) = all().into_iter().find(|plugin| plugin.id() == id) {
        return Some(plugin);
    }
    // A workspace member is a plugin of its own, but only if it is really there.
    rbit::modules()
        .into_iter()
        .any(|module| module.slug() == id)
        .then(|| Box::new(rbit::RbitModule::new(id)) as Box<dyn Plugin>)
}

pub fn ids() -> Vec<String> {
    all().iter().map(|plugin| plugin.id().to_string()).collect()
}

/// The rbit modules, as routes: the decomposition of the forge, in workspace
/// order. Empty when there is no workspace to decompose.
pub fn rbit_modules() -> Vec<String> {
    rbit::modules()
        .into_iter()
        .map(|module| module.slug().to_string())
        .collect()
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
            assert!(find(&id).is_some(), "plugin {id} is listed but not found");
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

    #[test]
    fn an_rbit_module_route_resolves_only_for_a_real_member() {
        let modules = rbit_modules();
        for id in &modules {
            assert!(find(id).is_some(), "{id} is a member but not a route");
        }
        // A name that looks like a module but is not in the workspace is a 404.
        assert!(find("rbit-not-a-crate").is_none());
    }
}
