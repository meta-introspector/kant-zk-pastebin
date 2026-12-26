//! A plugin's card, as a fragment.
//!
//! The paste page splices plugin cards into its own HTML (`get_paste` asks each
//! module `is_x(body)` and splices the card that answers yes). That makes a
//! plugin *visible* but not *addressable*: nothing outside the page can ask for
//! one, so a tile cannot contain a plugin and a paste cannot carry a tile that
//! does.
//!
//! This module closes that gap by naming the render. Every arm below is the same
//! function the paste page calls, with the same arguments and the same trigger,
//! and what is new is the route in front of it (`GET /plugin/{name}/{id}`). With
//! a URL the card is a fragment, and a fragment is what `kant-tile/1` composes:
//!
//! ```text
//! paste (a mount document)
//!   → tile      <kant-tile name="plugin" path="gallery/<content-paste>">
//!     → card    GET /plugin/gallery/<content-paste>
//!       → content  the cards the paste's own bytes asked for
//! ```
//!
//! Three rules keep this honest:
//!
//! - **The same trigger.** A card renders here only if the paste carries that
//!   plugin's marker, exactly as on the paste page. Without this, the route would
//!   be a way to see a host-state card (zone, SELinux, zkperf) from a paste that
//!   never mentioned it — a widening nobody asked for.
//! - **Only the spliced cards.** The list is the set `get_paste` actually
//!   splices, not every registered plugin. A registered plugin with a renderer
//!   but no marker is a tile, and it already has a mount; adding it here would
//!   invent a second way to reach it. All 37 hand-written content-triggered
//!   cards are ported (the registry renderers gained dedicated `get_paste`
//!   slots alongside `fast`, `pipeline` and `vendormod`); `[[tile-plugins]]`
//!   is a *collection* card, not one of them.
//! - **A reader.** Only renderers are called. The cards that *do* things put
//!   those things behind their own API and a button, which is why they can be
//!   composed at all.
//!
//! A renderer that returns nothing is a 404, not an empty frame: an empty
//! fragment inside a page is invisible and reads as a broken mount, while a 404
//! names the reason.
//!
//! Adding a plugin is one arm in [`card`] and one entry in [`PORTED`]. The
//! catalog route answers from [`PORTED`], so a mount that lists plugins and the
//! endpoint that renders them cannot disagree.

/// The plugin cards the paste page splices, and so the ones a mount may name.
pub const PORTED: &[&str] = &[
    "gallery",
    "goap",
    "pipelight",
    "composition",
    "plan",
    "approval",
    "restore",
    "github",
    "links",
    "git2nora",
    "lean_ctx",
    "ghzone",
    "selinux",
    "pr_queue",
    "zkperf",
    "repo_onboard",
    "ops",
    "qr",
    "gui2proof",
    "repocache",
    "stegno",
    "task_enricher",
    "git",
    "forgejo",
    "nora",
    "pipelite",
    "pipeline",
    "shmem",
    "sops",
    "tantivy",
    "fs_dedup",
    "ipfs",
    "p2p",
    "screenshot",
    "fast",
    "vendormod",
    "deck",
];

/// The card for `name`, rendered from the paste's own bytes — or `None` when
/// the paste does not ask for it (no marker) or the name is not ported.
pub fn card(name: &str, paste_id: &str, base_path: &str, body: &str) -> Option<String> {
    use crate::plugins;

    let html = match name {
        // A view of this host's spool, filtered by whatever the paste says.
        "gallery" if plugins::gallery::is_gallery(body) => {
            plugins::gallery::render_tile_html(paste_id, base_path, body)
        }
        "goap" if plugins::goap::is_goap_config(body) => {
            plugins::goap::render_tile_html(paste_id, base_path)
        }
        "pipelight" if plugins::pipelight::is_pipelight_config(body) => {
            let names = plugins::pipelight::pipeline_names(body);
            plugins::pipelight::render_tile_html(paste_id, base_path, &names)
        }
        "composition" if plugins::composition::is_composition(body) => {
            plugins::composition::render_inline(paste_id, base_path, body)
        }
        // Parse-triggered cards: parsing *is* the test.
        "plan" => plugins::plan::parse(body)
            .map(|request| plugins::plan::render_tile_html(paste_id, base_path, &request))
            .unwrap_or_default(),
        "approval" => plugins::approval::parse(body)
            .map(|request| plugins::approval::render_tile_html(paste_id, base_path, &request))
            .unwrap_or_default(),
        "restore" => plugins::restore::parse(body)
            .map(|request| plugins::restore::render_tile_html(paste_id, base_path, &request))
            .unwrap_or_default(),
        "github" => {
            let refs = crate::github_refs::parse_refs(body);
            if refs.is_empty() {
                return None;
            }
            crate::github_refs::render_tile_html(paste_id, base_path, &refs)
        }
        "links" => {
            let links = plugins::links::links_for(body.as_bytes());
            if links.is_empty() {
                return None;
            }
            plugins::links::render_tiles(paste_id, base_path, &links, None)
        }
        "git2nora" if plugins::git2nora::is_publishable_crate(body) => {
            plugins::git2nora::render_git2nora_tile_html(paste_id, base_path)
        }
        "repocache" if plugins::repocache::is_repocache(body) => {
            plugins::repocache::render_repocache_tile_html(paste_id, base_path)
        }
        "stegno" if plugins::stegno::is_sfnft_collection(body) => {
            plugins::stegno::render_sfnft_collection_html(paste_id, base_path)
        }
        "stegno" if plugins::stegno::is_stegno_collection(body) => {
            plugins::stegno::render_stegno_collection_html(paste_id, base_path)
        }
        "lean_ctx" if plugins::lean_ctx::is_lean_ctx(body) => {
            plugins::lean_ctx::render_lean_ctx_tile_html(paste_id, base_path)
        }
        // Host-state cards: the marker is what makes them relevant, and it is
        // also what keeps this route from being a probe for them.
        "ghzone" if plugins::ghzone::is_ghzone(body) => {
            plugins::ghzone::render_ghzone_tile_html(base_path)
        }
        "selinux" if plugins::selinux::is_selinux(body) => {
            plugins::selinux::render_selinux_tile_html(base_path)
        }
        "pr_queue" if plugins::pr_queue::is_pr_queue(body) => {
            plugins::pr_queue::render_pr_queue_tile_html(base_path)
        }
        "zkperf" if plugins::zkperf::is_zkperf(body) => {
            plugins::zkperf::render_zkperf_tile_html(base_path)
        }
        // Rendered from a document inside the paste, not from the paste's id.
        "repo_onboard" if plugins::repo_onboard::is_repo_onboard(body) => {
            plugins::repo_onboard::render_tile_html(body, base_path)
        }
        // The ops board wants the first CID the paste names, which is how its
        // "read this CID as an archive" button knows what to open. A paste with
        // the marker and no CID still renders; the button just has nowhere to
        // point, which is the same thing the paste page does.
        "ops" if plugins::ops::is_ops(body) => {
            let cid = crate::cid_collection::cids_in(body)
                .into_iter()
                .next()
                .unwrap_or_default();
            plugins::ops::render_ops_tile_html(paste_id, base_path, &cid)
        }
        // Two markers, two cards, one name: a forge and its log are separate
        // halves of the same paste.
        "qr" if plugins::qr::is_qr(body) => {
            let mut html = String::new();
            if plugins::qr::is_forge(body) {
                html.push_str(&plugins::qr::render_forge_html(base_path));
            }
            if plugins::qr::is_telemetry(body) {
                html.push_str(&plugins::qr::render_telemetry_html(base_path));
            }
            html
        }
        "gui2proof" if plugins::gui2proof::is_gui2proof_config(body) => {
            plugins::gui2proof::render_tile_html(paste_id, base_path)
        }
        // Rendered from the paste's own document, like repo_onboard above.
        "task_enricher" if plugins::task_enricher::is_task_enricher(body) => {
            plugins::task_enricher::render_tile_html(body, base_path)
        }
        "git" if plugins::git::is_git(body) => {
            plugins::git::render_git_tile_html(paste_id, base_path)
        }
        "forgejo" if plugins::forgejo::is_forgejo(body) => {
            plugins::forgejo::render_forgejo_tile_html(paste_id, base_path)
        }
        "nora" if plugins::nora::is_nora(body) => {
            plugins::nora::render_nora_tile_html(
                paste_id,
                base_path,
                &plugins::nora::paste_crate_name(body).unwrap_or_default(),
            )
        }
        "pipelite" if plugins::pipelite::is_pipelite(body) => {
            plugins::pipelite::render_pipelite_tile_html(paste_id, base_path)
        }
        "pipeline" if plugins::pipeline::is_pipeline(body) => {
            let names = plugins::pipeline::pipeline_names_of(body);
            plugins::pipeline::render_pipeline_tile_html(paste_id, base_path, &names)
        }
        "shmem" if plugins::shmem::is_shmem(body) => {
            plugins::shmem::render_shmem_tile_html(paste_id, base_path)
        }
        "sops" if plugins::sops::is_sops(body) => {
            plugins::sops::render_sops_tile_html(paste_id, base_path)
        }
        "tantivy" if plugins::tantivy::is_tantivy(body) => {
            plugins::tantivy::render_tantivy_tile_html(paste_id, base_path)
        }
        "fs_dedup" if plugins::fs_dedup::is_fs_dedup(body) => {
            plugins::fs_dedup::render_tile_html(body, base_path, paste_id)
        }
        "ipfs" if plugins::ipfs::is_ipfs(body) => {
            plugins::ipfs::render_ipfs_tile_html(paste_id, base_path, body)
        }
        "p2p" if plugins::p2p::is_p2p(body) => {
            plugins::p2p::render_p2p_tile_html(paste_id, base_path)
        }
        "screenshot" if plugins::screenshot::is_screenshot(body) => {
            plugins::screenshot::render_screenshot_tile_html(paste_id, base_path)
        }
        "fast" if plugins::fast::is_fast(body) => {
            plugins::fast::render_fast_tile_html(paste_id, base_path)
        }
        "vendormod" if plugins::vendormod::is_vendormod(body) => {
            plugins::vendormod::render_vendormod_tile_html(paste_id, base_path)
        }
        "deck" if plugins::deck::is_deck(body) => {
            plugins::deck::render_deck_tile_html(paste_id, base_path)
        }
        _ => return None,
    };

    (!html.trim().is_empty()).then_some(html)
}

/// What a mount should point at, for a reader who landed on `/plugin`.
pub fn catalog() -> Vec<(&'static str, String)> {
    PORTED
        .iter()
        .map(|name| (*name, format!("/plugin/{name}/<paste-id>")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_names_and_unmarked_pastes_both_answer_none() {
        assert!(card("no-such-plugin", "id", "", "").is_none());
        // The trigger is the marker: prose about a zone is not a zone paste.
        assert!(card("ghzone", "id", "", "just prose").is_none());
        assert!(card("selinux", "id", "", "just prose").is_none());
    }

    #[test]
    fn a_marked_paste_renders_its_card() {
        let html = card("ghzone", "20260101_example", "/pastebin", "gh-zone://status")
            .expect("card");
        assert!(html.contains("ghzone-tile"));
        let gallery = card("gallery", "20260101_example", "/pastebin", "@gallery cat=svg")
            .expect("card");
        assert!(gallery.contains("cat=svg") || gallery.contains("svg"));
    }

    #[test]
    fn the_catalog_names_the_ported_cards() {
        for (name, route) in catalog() {
            assert!(PORTED.contains(&name));
            assert!(route.contains(&format!("/plugin/{name}/")));
        }
        assert_eq!(catalog().len(), PORTED.len());
    }
}
