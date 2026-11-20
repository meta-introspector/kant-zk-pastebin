//! `/door` — a page of this server, rendered into a fixed ASCII frame.
//!
//! The door itself (geometry, the two renderers, the frame) is `door-core`, the
//! same crate the `obscura_door` tile plugin links against. This module is the
//! route: it turns a query string into a door spec, renders it off the async
//! workers, and answers either as a page (a form plus the frame) or as the
//! frame alone (`?format=text`), which is what you want in a terminal. A client
//! that does not ask for HTML — `curl`, a script, `Accept: */*` — gets the frame
//! without having to remember the flag.
//!
//! The same door is offered three more ways, for clients that would rather not
//! be handed a finished page:
//!
//! * `GET /door/api` — the page's text, the window, and the links in it, as
//!   JSON. The server does the fetching (it can reach its own pages); the client
//!   does the layout.
//! * `GET /door/client` — a page whose frame is drawn in the browser from that
//!   JSON by `door.wasm`, the same layout code compiled for wasm.
//! * `GET /door/door.wasm` — that module, for the page and for anyone else.
//!
//! Two properties are worth stating because they are deliberate:
//!
//! * A door here renders *this* server's pages by default. An absolute URL to
//!   another host is refused unless `DOOR_ALLOW_REMOTE=1`: the source renderer
//!   would otherwise let anyone on the internet ask this process to fetch any
//!   plain-HTTP address it can reach.
//! * The default renderer is `source`, not the browser. It reads the page's own
//!   HTML over a socket, so `/door` works on a machine with no browser
//!   installed; `?renderer=browser` asks for Obscura when it is there.

use std::collections::HashMap;
use std::env;

use actix_web::{web, HttpRequest, HttpResponse, HttpResponseBuilder};
use door_core::{Door, Renderer, Spec};

use crate::handlers::normalized_base_url;

/// A door spec from a query string. `url` names the page, `cols`/`rows` (or
/// `Door: 100x30` as one `door=` value) its window, `renderer` its renderer, and
/// `from`/`skip` says where in a long page the window starts.
pub fn spec_from_pairs(pairs: &[(String, String)], origin: &str) -> Spec {
    let mut spec = Spec::from_query(pairs, origin, None);
    // The route draws this server's pages, which it can read directly. A
    // browser is the exception, so it is opt-in here rather than the default.
    if !pairs.iter().any(|(k, _)| k.eq_ignore_ascii_case("renderer")) {
        spec.renderer = Renderer::Source;
    }
    spec
}

/// Whether to answer with the frame alone rather than the page that shows it.
///
/// `?format=text` (or a bare `?text`) asks outright. Without either, the
/// client's `Accept` decides: a browser lists `text/html` and gets the page, a
/// terminal (`curl` sends `Accept: */*`) gets the frame. So
/// `curl 'host:8090/door?url=/tiles'` is a door, and the same URL in a browser
/// is the door plus the form that made it.
pub fn wants_text(format: Option<&str>, has_text_flag: bool, accept: Option<&str>) -> bool {
    if let Some(format) = format {
        return format.eq_ignore_ascii_case("text");
    }
    if has_text_flag {
        return true;
    }
    let accept = match accept {
        Some(accept) => accept.to_ascii_lowercase(),
        // A request that says nothing about what it wants is not a browser.
        None => return true,
    };
    match (accept.find("text/html"), accept.find("text/plain")) {
        // Both named: whichever was asked for first wins.
        (Some(html), Some(plain)) => plain < html,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

fn allow_remote() -> bool {
    matches!(
        env::var("DOOR_ALLOW_REMOTE").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

/// The refusal for a page that is not on this server, as a rendered door, or
/// `None` when the door may go ahead.
pub fn guard(spec: &Spec, origin: &str) -> Option<Door> {
    let target_origin = door_core::origin_of(&spec.url())?;
    // `origin` may carry a base path (`http://host/kant`); the authority is
    // what decides whether a page is on this server.
    let here = door_core::origin_of(origin);
    if Some(&target_origin) == here.as_ref() || allow_remote() {
        return None;
    }
    Some(door_core::compose_error(
        spec,
        spec.url(),
        &format!(
            "a door on this server renders this server's pages ({origin}); {target_origin} is another host (set DOOR_ALLOW_REMOTE=1 to allow it)"
        ),
        0,
    ))
}

/// GET /door — render a page into a frame.
pub async fn door_page(
    req: HttpRequest,
    query: web::Query<HashMap<String, String>>,
) -> actix_web::Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let origin = normalized_base_url(&req, &base_path);
    let pairs: Vec<(String, String)> = query
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let spec = spec_from_pairs(&pairs, &origin);

    let as_text = wants_text(
        query.get("format").map(String::as_str),
        query.contains_key("text"),
        req.headers()
            .get(actix_web::http::header::ACCEPT)
            .and_then(|value| value.to_str().ok()),
    );

    let door = match guard(&spec, &origin) {
        Some(refused) => refused,
        None => {
            let spec = spec.clone();
            // Rendering blocks: a browser is a child process, the source
            // renderer is a socket that may take a second. Neither belongs on
            // an async worker.
            web::block(move || door_core::render(&spec))
                .await
                .map_err(|e| {
                    actix_web::error::ErrorInternalServerError(format!("door render failed: {e}"))
                })?
        }
    };

    if as_text {
        // A frame that says what it is: a script can size the next window from
        // these instead of counting the columns of the title line.
        let mut response = HttpResponse::Ok();
        header(&mut response, "X-Door-Window", format!("{}x{}", door.cols, door.rows));
        header(&mut response, "X-Door-From", spec.skip + 1);
        header(&mut response, "X-Door-Lines", door.lines);
        header(&mut response, "X-Door-Renderer", spec.renderer.name());
        header(&mut response, "X-Door-Took-Ms", door.took_ms);
        header(&mut response, "X-Door-Url", spec.url());
        return Ok(response
            .content_type("text/plain; charset=utf-8")
            .body(format!("{}\n", door.text())));
    }

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(page(&spec, &door, &base_path)))
}

/// GET /door/api — a door as data.
///
/// The server fetches (it is the only one of the pair that can reach this
/// server's pages), and answers with the page's text, the window that would show
/// it, and the links in it. A client that draws its own frame — the browser page
/// below, the TUI in `door-core`'s binary — composes from exactly the text the
/// route would have drawn from, so the two cannot disagree about the page.
pub async fn door_api(
    req: HttpRequest,
    query: web::Query<HashMap<String, String>>,
) -> actix_web::Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let origin = normalized_base_url(&req, &base_path);
    let pairs: Vec<(String, String)> = query
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let spec = spec_from_pairs(&pairs, &origin);

    let (door, text) = match guard(&spec, &origin) {
        Some(refused) => (refused, String::new()),
        None => {
            let spec = spec.clone();
            web::block(move || door_core::render_keeping_text(&spec))
                .await
                .map_err(|e| {
                    actix_web::error::ErrorInternalServerError(format!("door render failed: {e}"))
                })?
        }
    };

    let body = serde_json::json!({
        "url": spec.target,
        "path": spec.url(),
        "origin": origin,
        "cols": spec.cols,
        "rows": spec.rows,
        "from": spec.skip + 1,
        "renderer": spec.renderer.name(),
        "took_ms": door.took_ms,
        "lines": door.lines,
        "text": text,
        "links": door_core::links(&text),
        "error": door.error,
    });
    Ok(HttpResponse::Ok()
        .content_type("application/json; charset=utf-8")
        .body(body.to_string()))
}

/// GET /door/client — the door page for a client that draws its own frame.
///
/// The form and an empty `<pre>`: `client.js` asks `/door/api` for the text and
/// `/door/door.wasm` for the layout, and the frame in the browser is drawn by
/// `door-core` compiled to wasm. The server never renders this page's frame, so
/// the page is the same size whatever the page being shown.
pub async fn door_client(
    req: HttpRequest,
    query: web::Query<HashMap<String, String>>,
) -> actix_web::Result<HttpResponse> {
    let base_path = env::var("BASE_PATH").unwrap_or_default();
    let origin = normalized_base_url(&req, &base_path);
    let pairs: Vec<(String, String)> = query
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let spec = spec_from_pairs(&pairs, &origin);
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(client_page(&spec, &base_path)))
}

/// GET /door/client.js — the browser client. Not linked into the page inline:
/// it is the same file for every door, so a browser fetches it once.
pub async fn door_client_js() -> HttpResponse {
    HttpResponse::Ok()
        .content_type("application/javascript; charset=utf-8")
        .body(CLIENT_JS)
}

const CLIENT_JS: &str = include_str!("../assets/door-client.js");

/// Where the wasm module is, if this server can find it.
///
/// The module is this crate's layout code built for `wasm32-unknown-unknown`, so
/// it is an artifact rather than a dependency of the server binary: `$DOOR_WASM`,
/// the build tree, or an installed copy. A server that has not built it says so
/// — serving a page whose frame never arrives would be a door that looks dead.
fn wasm_path() -> Result<String, String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(path) = env::var("DOOR_WASM") {
        candidates.push(path);
    }
    candidates.push("door.wasm".to_string());
    candidates.push("tiles/door-wasm/door.wasm".to_string());
    if let Ok(home) = env::var("HOME") {
        candidates.push(format!("{home}/.local/lib/door/door.wasm"));
    }
    for candidate in &candidates {
        if std::path::Path::new(candidate).is_file() {
            return Ok(candidate.clone());
        }
    }
    Err(format!(
        "no door.wasm (looked in {}); build it with scripts/door-install.sh or set DOOR_WASM",
        candidates.join(", ")
    ))
}

/// GET /door/door.wasm — the layout, for the client page and for any other host
/// that would rather run a module than a binary.
pub async fn door_wasm() -> actix_web::Result<HttpResponse> {
    let path = wasm_path().map_err(actix_web::error::ErrorNotFound)?;
    let bytes = std::fs::read(&path)
        .map_err(|e| actix_web::error::ErrorInternalServerError(format!("reading {path}: {e}")))?;
    Ok(HttpResponse::Ok()
        .content_type("application/wasm")
        .body(bytes))
}

/// The client page. A form in the query string, a frame that arrives empty.
fn client_page(spec: &Spec, base_path: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Door client — {target}</title>
<style>
  body {{ font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif; margin: 0; padding: 20px; background: #1a1a2e; color: #e0e0e0; }}
  h1 {{ color: #4cc9f0; border-bottom: 2px solid #4cc9f0; padding-bottom: 10px; }}
  a {{ color: #4cc9f0; }}
  .nav a {{ margin-right: 15px; }}
  form {{ margin: 14px 0; display: flex; flex-wrap: wrap; gap: 10px; align-items: flex-end; }}
  label {{ display: flex; flex-direction: column; font-size: 0.75rem; color: #9aa4b2; }}
  input, select {{ background: #0f1524; color: #e0e0e0; border: 1px solid #2a3a5e; padding: 5px 7px; border-radius: 3px; }}
  input[name=url] {{ width: 32rem; max-width: 60vw; }}
  button {{ background: #4cc9f0; color: #08111f; border: none; padding: 7px 14px; border-radius: 3px; font-weight: 600; cursor: pointer; }}
  pre.ascii-door {{ background: #0f1524; border: 1px solid #2a3a5e; padding: 10px; overflow-x: auto; line-height: 1.15; font-size: 13px; }}
  .note {{ color: #9aa4b2; font-size: 0.85rem; max-width: 70rem; }}
  .err {{ color: #e84b3d; }}
  #links a {{ margin-right: 12px; }}
  code {{ background: #0f1524; padding: 2px 5px; border-radius: 3px; }}
</style>
</head>
<body id="door" data-api="{base_path}/door/api" data-wasm="{base_path}/door/door.wasm">
<div class="nav"><a href="{base_path}/">🏠 Home</a><a href="{base_path}/browse">📚 Browse</a><a href="{base_path}/tiles">🧱 Tiles</a><a href="{base_path}/door">🖥 Door</a></div>
<h1>🖥 Door client</h1>
<p class="note">This frame is drawn in your browser. The server only fetched the page and
handed over its text (<code>/door/api</code>); the layout is <code>door.wasm</code> — the same
<code>door-core</code> the terminal and the server use, compiled for wasm. The empty
<code>&lt;pre&gt;</code> below is all the HTML there is.</p>
<form id="door-form" method="get" action="{base_path}/door/client">
  <label>page <input name="url" value="{target}" placeholder="/tiles"></label>
  <label>cols <input name="cols" type="number" value="{cols}" min="40" max="200"></label>
  <label>rows <input name="rows" type="number" value="{rows}" min="8" max="100"></label>
  <label>from line <input name="from" type="number" value="{from}" min="1"></label>
  <button type="submit">Draw</button>
</form>
<p class="note" id="status">loading…</p>
<pre class="ascii-door" id="frame"></pre>
<p class="note" id="links"></p>
<p class="note"><a href="{base_path}/door?url={target}&amp;cols={cols}&amp;rows={rows}">the server-rendered door</a> ·
<a href="{base_path}/door?url={target}&amp;cols={cols}&amp;rows={rows}&amp;format=text">the frame as curl sees it</a></p>
<script src="{base_path}/door/client.js"></script>
</body>
</html>"#,
        base_path = input(base_path),
        target = input(&spec.target),
        cols = spec.cols,
        rows = spec.rows,
        from = spec.skip + 1,
    )
}

/// Add a response header, skipping values a header cannot carry (a page target
/// with a non-ASCII path, say) rather than failing the whole frame over a label.
fn header(response: &mut HttpResponseBuilder, name: &'static str, value: impl std::fmt::Display) {
    let text = value.to_string();
    if let Ok(value) = actix_web::http::header::HeaderValue::from_str(&text) {
        response.insert_header((name, value));
    }
}

fn input(value: &str) -> String {
    door_core::html_escape(value)
}

/// A link to the same door, `&from=` and all, so following it does not quietly
/// jump back to the top of the page — the one thing that would make a window
/// useless for reading.
fn door_query(spec: &Spec, renderer: Renderer) -> String {
    let mut query = format!(
        "url={url}&cols={cols}&rows={rows}&renderer={renderer}",
        url = urlencoding::encode(&spec.target),
        cols = spec.cols,
        rows = spec.rows,
        renderer = renderer.name(),
    );
    if spec.skip > 0 {
        query.push_str(&format!("&from={}", spec.skip + 1));
    }
    query
}

fn text_link(spec: &Spec, base_path: &str) -> String {
    format!(
        "{base}/door?{query}&format=text",
        base = base_path,
        query = door_query(spec, spec.renderer)
    )
}

/// The door as a page: the form that asks for a door, and the door it just
/// drew. The frame is the same `door-core` card the tile plugin returns, so a
/// door looks the same wherever it is shown.
fn page(spec: &Spec, door: &Door, base_path: &str) -> String {
    let renderers = [Renderer::Source, Renderer::Browser]
        .iter()
        .map(|renderer| {
            format!(
                "<option value=\"{name}\"{selected}>{name}</option>",
                name = renderer.name(),
                selected = if *renderer == spec.renderer { " selected" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join("");

    let error = door
        .error
        .as_ref()
        .map(|e| format!("<p class=\"err\">{}</p>", input(e)))
        .unwrap_or_default();

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Door — {target}</title>
<style>
  body {{ font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif; margin: 0; padding: 20px; background: #1a1a2e; color: #e0e0e0; }}
  h1 {{ color: #4cc9f0; border-bottom: 2px solid #4cc9f0; padding-bottom: 10px; }}
  a {{ color: #4cc9f0; }}
  .nav a {{ margin-right: 15px; }}
  form {{ margin: 14px 0; display: flex; flex-wrap: wrap; gap: 10px; align-items: flex-end; }}
  label {{ display: flex; flex-direction: column; font-size: 0.75rem; color: #9aa4b2; }}
  input, select {{ background: #0f1524; color: #e0e0e0; border: 1px solid #2a3a5e; padding: 5px 7px; border-radius: 3px; }}
  input[name=url] {{ width: 32rem; max-width: 60vw; }}
  button {{ background: #4cc9f0; color: #08111f; border: none; padding: 7px 14px; border-radius: 3px; font-weight: 600; cursor: pointer; }}
  .err {{ color: #e84b3d; }}
  .note {{ color: #9aa4b2; font-size: 0.85rem; max-width: 70rem; }}
  code {{ background: #0f1524; padding: 2px 5px; border-radius: 3px; }}
</style>
</head>
<body>
<div class="nav"><a href="{base_path}/">🏠 Home</a><a href="{base_path}/browse">📚 Browse</a><a href="{base_path}/tiles">🧱 Tiles</a><a href="{base_path}/door">🖥 Door</a></div>
<h1>🖥 Door</h1>
<p class="note">A door is a fixed window — 80 columns by 20 rows by default — through which a
page is shown as text. <code>source</code> reads this server's HTML over a socket;
<code>obscura</code> asks the Obscura browser for its own markdown dump. The frame is
exactly the size asked for, and a page longer than it ends with a count of the lines it
could not show. A long page is read a window at a time, so <code>from</code> (a line
number) or <code>skip</code> (lines to drop) starts the window further down — and the
window begins with a count of the lines above it. A paste says the same thing with
<code>From: 41</code>.</p>
<form method="get" action="{base_path}/door">
  <label>page <input name="url" value="{target}" placeholder="/tiles"></label>
  <label>cols <input name="cols" type="number" value="{cols}" min="40" max="200"></label>
  <label>rows <input name="rows" type="number" value="{rows}" min="8" max="100"></label>
  <label>renderer <select name="renderer">{renderers}</select></label>
  <label>from line <input name="from" type="number" value="{from}" min="1"></label>
  <button type="submit">Draw</button>
</form>
<p class="note"><a href="{base_path}{text_query}">this door as plain text</a> ·
<a href="{base_path}/door?{browser_query}">the same page through obscura</a> ·
<a href="{base_path}/door/client?{client_query}">drawn in your browser</a> ·
{lines} line(s) of page{from_note}, {took} ms</p>
{error}
{door}
</body>
</html>"#,
        base_path = input(base_path),
        target = input(&spec.target),
        cols = spec.cols,
        rows = spec.rows,
        renderers = renderers,
        text_query = input(&text_link(spec, "")),
        browser_query = input(&door_query(spec, Renderer::Browser)),
        client_query = input(&format!(
            "url={url}&cols={cols}&rows={rows}{from}",
            url = urlencoding::encode(&spec.target),
            cols = spec.cols,
            rows = spec.rows,
            from = if spec.skip > 0 {
                format!("&from={}", spec.skip + 1)
            } else {
                String::new()
            },
        )),
        from = spec.skip + 1,
        from_note = if spec.skip > 0 {
            format!(" (window from line {})", spec.skip + 1)
        } else {
            String::new()
        },
        lines = door.lines,
        took = door.took_ms,
        error = error,
        door = door.html(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_route_reads_this_server_by_default() {
        let spec = spec_from_pairs(&[], "http://127.0.0.1:18090");
        assert_eq!(spec.target, "/");
        assert_eq!((spec.cols, spec.rows), (80, 20));
        assert_eq!(spec.renderer, Renderer::Source);
        assert_eq!(spec.url(), "http://127.0.0.1:18090/");

        // A browser is opt-in on the route, and a size can be asked for.
        let pairs = vec![
            ("url".to_string(), "/tiles".to_string()),
            ("cols".to_string(), "100".to_string()),
            ("rows".to_string(), "30".to_string()),
            ("renderer".to_string(), "browser".to_string()),
        ];
        let spec = spec_from_pairs(&pairs, "http://127.0.0.1:18090");
        assert_eq!(spec.target, "/tiles");
        assert_eq!((spec.cols, spec.rows), (100, 30));
        assert_eq!(spec.renderer, Renderer::Browser);
    }

    #[test]
    fn a_door_will_not_fetch_another_host_without_being_asked() {
        let origin = "http://127.0.0.1:18090";
        let mut spec = Spec::new(origin, "/tiles");
        assert!(guard(&spec, origin).is_none());

        spec.target = "http://example.com/".to_string();
        let refused = guard(&spec, origin).expect("another host is refused");
        assert!(refused.error.unwrap().contains("DOOR_ALLOW_REMOTE"));
        assert_eq!(refused.frame.len(), 20);
    }

    #[test]
    fn the_route_can_open_a_window_partway_into_a_page() {
        let pairs = vec![
            ("url".to_string(), "/paste/long".to_string()),
            ("from".to_string(), "41".to_string()),
        ];
        let spec = spec_from_pairs(&pairs, "http://127.0.0.1:18090");
        assert_eq!(spec.skip, 40);

        let mut body = String::new();
        for i in 1..=80 {
            body.push_str(&format!("line {i}\n\n"));
        }
        let door = door_core::compose(&spec, spec.url(), &body, 2);
        assert!(door.text().contains("... 40 earlier lines"), "{}", door.text());
        assert!(door.text().contains("line 41"), "{}", door.text());

        // The form and the links carry the window: a door that forgets its
        // offset on the next click is a door you cannot read with.
        let html = page(&spec, &door, "");
        assert!(html.contains("name=\"from\" type=\"number\" value=\"41\""), "{html}");
        // `&` is escaped in the href, as it must be for the link to be a link.
        assert!(html.contains("from=41&amp;format=text"), "{html}");
        assert!(html.contains("(window from line 41)"), "{html}");
        // One renderer per link, not two that disagree by position.
        assert_eq!(html.matches("renderer=").count(), 2, "{html}");
    }

    #[test]
    fn a_terminal_gets_the_frame_and_a_browser_gets_the_page() {
        // curl, wget, a script: no format asked for, and no HTML in Accept.
        assert!(wants_text(None, false, Some("*/*")));
        assert!(wants_text(None, false, None));
        assert!(wants_text(None, false, Some("text/plain")));
        // A browser asks for the page.
        assert!(!wants_text(
            None,
            false,
            Some("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
        ));
        // An explicit format beats Accept, either way.
        assert!(wants_text(Some("text"), false, Some("text/html")));
        assert!(!wants_text(Some("html"), false, Some("*/*")));
        assert!(wants_text(None, true, Some("text/html")));
    }

    #[test]
    fn the_page_shows_the_frame_and_the_form_that_made_it() {
        let spec = spec_from_pairs(
            &[("url".to_string(), "/tiles".to_string())],
            "http://127.0.0.1:18090",
        );
        let door = door_core::compose(
            &spec,
            spec.url(),
            "# Tiles\n\n| tile | targets |\n| org_tile | native |\n",
            7,
        );
        let html = page(&spec, &door, "");
        assert!(html.contains("ascii-door"), "{html}");
        assert!(html.contains("name=\"url\" value=\"/tiles\""), "{html}");
        assert!(html.contains("format=text"), "{html}");
        assert!(html.contains("org_tile"), "{html}");
        // The frame in the page is the frame, not an escaped table.
        assert_eq!(found_frame_lines(&html), 20, "a page door is 20 rows");
    }

    #[test]
    fn the_client_page_is_a_form_and_an_empty_frame() {
        let spec = spec_from_pairs(
            &[("url".to_string(), "/tiles".to_string())],
            "http://127.0.0.1:18090",
        );
        let html = client_page(&spec, "");
        assert!(html.contains("data-api=\"/door/api\""), "{html}");
        assert!(html.contains("data-wasm=\"/door/door.wasm\""), "{html}");
        assert!(
            html.contains("<pre class=\"ascii-door\" id=\"frame\"></pre>"),
            "the frame arrives empty: the browser draws it"
        );
        assert!(html.contains("/door/client.js"), "{html}");

        // The server page offers the client page, and the offer carries the
        // window but not a renderer: the client always composes source text.
        let door = door_core::compose(&spec, spec.url(), "# hi\n", 0);
        let page = page(&spec, &door, "");
        assert!(page.contains("drawn in your browser"), "{page}");
        assert!(page.contains("/door/client?url=%2Ftiles"), "{page}");
        assert_eq!(page.matches("renderer=").count(), 2, "{page}");
    }

    fn found_frame_lines(html: &str) -> usize {
        let start = html.find("<pre class=\"ascii-door\"").unwrap();
        let end = start + html[start..].find("</pre>").unwrap();
        let frame = &html[start..end];
        frame.matches('\n').count() + 1
    }
}
