//! `pipeline` — the CLI and the service, from one binary.
//!
//! Two jobs, because they are two ends of the same call:
//!
//!   - a terminal client: `ls`, `status`, `logs`, `run`. It reads the same
//!     `.pipelight` state the tile does, and starts a run through the service
//!     (or with `--local`, in this terminal, when there is no service).
//!   - the service itself: `serve`, the only process that may start a pipeline.
//!     Its allowlist is fixed at startup; a request cannot widen it.
//!
//! Usage:
//!
//!   pipeline ls [--all] [--json]
//!   pipeline status <name> [--json]
//!   pipeline logs <name>
//!   pipeline run <name> [--wait] [--local]
//!   pipeline serve [--port 8092] [--allow a,b] [--root DIR] [--pipelight BIN]

use std::path::PathBuf;
use std::time::Duration;

use pipeline::model;
use pipeline::{api, pipelight_bin, root, service};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match run(&args) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("{message}");
            1
        }
    };
    std::process::exit(code);
}

fn flag(args: &[String], name: &str) -> Option<String> {
    let at = args.iter().position(|arg| arg == name)?;
    args.get(at + 1).cloned()
}

fn has(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

fn run(args: &[String]) -> Result<i32, String> {
    let command = args.first().map(|s| s.as_str()).unwrap_or("");
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();
    let name = rest
        .iter()
        .find(|arg| !arg.starts_with("--"))
        .cloned()
        .unwrap_or_default();

    match command {
        "ls" | "list" => ls(&rest),
        "status" => status(&name),
        "logs" => logs(&name),
        "run" => start(&name, &rest),
        "serve" => serve(&rest),
        "help" | "--help" | "-h" | "" => {
            println!("{}", HELP);
            Ok(0)
        }
        other => Err(format!("unknown command '{other}'\n\n{HELP}")),
    }
}

const HELP: &str = "\
pipeline — pipelight pipelines as a zos plugin

  pipeline ls [--all] [--json]     declared pipelines and their last run
  pipeline status <name> [--json]  one pipeline
  pipeline logs <name>             its last run's output tail
  pipeline run <name> [--wait] [--local]
                                   start it through the service (or locally)
  pipeline serve [--port N] [--allow a,b] [--root DIR] [--pipelight BIN]

environment: PIPELIGHT_ROOT (repository), PIPELIGHT_BIN, PIPELINE_API (host:port)";

fn declared() -> Vec<model::Pipeline> {
    std::fs::read_to_string(root().join("pipelight.toml"))
        .map(|text| model::declared(&text))
        .unwrap_or_default()
}

fn ls(args: &[String]) -> Result<i32, String> {
    let runs = model::load_runs(&root());
    let all = has(args, "--all");
    let pipelines: Vec<model::Pipeline> = declared()
        .into_iter()
        .filter(|pipeline| all || pipeline.touches_nora())
        .collect();
    if has(args, "--json") {
        let list: Vec<serde_json::Value> = pipelines
            .iter()
            .map(|pipeline| {
                let run = runs.iter().find(|run| run.name == pipeline.name);
                serde_json::json!({
                    "name": pipeline.name,
                    "steps": pipeline.steps.len(),
                    "state": run.map(|run| run.state).unwrap_or("never run"),
                    "progress": run.map(|run| run.progress()),
                    "started": run.map(|run| run.started.clone()),
                    "pid": run.and_then(|run| run.pid),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into()));
        return Ok(0);
    }
    println!("root {}", root().display());
    println!("{:<26} {:<10} {:>7}  started", "pipeline", "state", "steps");
    for pipeline in pipelines {
        let run = runs.iter().find(|run| run.name == pipeline.name);
        println!(
            "{:<26} {:<10} {:>7}  {}",
            pipeline.name,
            run.map(|run| run.state).unwrap_or("never run"),
            run.map(|run| run.progress()).unwrap_or_else(|| format!("0/{}", pipeline.steps.len())),
            run.map(|run| run.started.clone()).unwrap_or_default()
        );
    }
    Ok(0)
}

fn status(name: &str) -> Result<i32, String> {
    if name.is_empty() {
        return Err("usage: pipeline status <name>".into());
    }
    let pipeline = declared()
        .into_iter()
        .find(|pipeline| pipeline.name == name)
        .ok_or_else(|| format!("no pipeline named '{name}' in {}", root().join("pipelight.toml").display()))?;
    let run = model::load_run(&root(), name);
    println!("{name}  ({} steps declared)", pipeline.steps.len());
    match &run {
        None => println!("never run in {}", root().display()),
        Some(run) => {
            println!("state   {}", run.state);
            if run.raw != run.state {
                println!("raw     {}", run.raw);
            }
            println!("uuid    {}", run.uuid);
            println!("started {}", run.started);
            if let Some(ended) = &run.ended {
                println!("ended   {ended}");
            }
            if let Some(pid) = run.pid {
                println!("pid     {pid}{}", if model::alive(pid) { " (alive)" } else { " (gone)" });
            }
            for step in &run.steps {
                println!("  {:<28} {}", step.name, step.state);
            }
        }
    }
    Ok(0)
}

fn logs(name: &str) -> Result<i32, String> {
    if name.is_empty() {
        return Err("usage: pipeline logs <name>".into());
    }
    let run = model::load_run(&root(), name)
        .ok_or_else(|| format!("no run of '{name}' recorded"))?;
    for step in &run.steps {
        if step.output.is_empty() {
            continue;
        }
        println!("--- {} ({}) ---", step.name, step.state);
        println!("{}", step.output);
    }
    Ok(0)
}

fn start(name: &str, args: &[String]) -> Result<i32, String> {
    if name.is_empty() {
        return Err("usage: pipeline run <name>".into());
    }
    if has(args, "--local") {
        // No service: this terminal is the executor, and its own stdio is the
        // log. Refused by the service for the same reason it is useful here —
        // there is no allowlist, so a human typed the name.
        let status = std::process::Command::new(pipelight_bin())
            .arg("--attach")
            .arg("run")
            .arg(name)
            .current_dir(root())
            .status()
            .map_err(|error| format!("could not exec {}: {error}", pipelight_bin().display()))?;
        return Ok(status.code().unwrap_or(1));
    }

    let address = api::service_address();
    let (status, body) = api::call(
        &address,
        "POST",
        &format!("/api/pipelines/{name}/run"),
        Some("{}"),
        Duration::from_secs(10),
    )
    .map_err(|reason| format!("{reason}\n\nstart the service with: pipeline serve --allow {name}"))?;
    if !(200..300).contains(&status) {
        return Err(format!("service refused: HTTP {status} — {}", body.trim()));
    }
    println!("{}", body.trim());
    if !has(args, "--wait") {
        println!("watching: pipeline logs {name}   (or --wait to follow here)");
        return Ok(0);
    }

    // Follow until the service stops saying running.
    let mut seen = String::new();
    loop {
        std::thread::sleep(Duration::from_secs(2));
        let Ok((200, body)) = api::call(
            &address,
            "GET",
            &format!("/api/pipelines/{name}/logs"),
            None,
            Duration::from_secs(5),
        ) else {
            eprintln!("(service stopped answering)");
            return Ok(1);
        };
        let value: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        let state = value["state"].as_str().unwrap_or("unknown").to_string();
        let output = value["output"].as_str().unwrap_or("").to_string();
        if output != seen {
            // Print only what is new, so following a build reads like a build.
            let delta = match output.strip_prefix(seen.as_str()) {
                Some(delta) => delta.to_string(),
                None => output.clone(),
            };
            print!("{delta}");
            seen = output;
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
        }
        if state != "running" {
            println!(
                "\n{name}: {state}{}",
                match value["exit"].as_i64() {
                    Some(exit) => format!(" (exit {exit})"),
                    None => String::new(),
                }
            );
            return Ok(if state == "ok" { 0 } else { 1 });
        }
    }
}

fn serve(args: &[String]) -> Result<i32, String> {
    let port: u16 = match flag(args, "--port") {
        Some(value) => value.parse().map_err(|_| format!("'{value}' is not a port"))?,
        None => std::env::var("PIPELINE_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(8092),
    };
    let host = flag(args, "--host")
        .or_else(|| std::env::var("PIPELINE_HOST").ok())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let root_dir: PathBuf = flag(args, "--root").map(PathBuf::from).unwrap_or_else(root);
    let bin: PathBuf = flag(args, "--pipelight")
        .map(PathBuf::from)
        .unwrap_or_else(pipelight_bin);

    // The allowlist defaults to the nora publishers declared in the file: the
    // narrowest list that makes the tile's own page work, and still a decision
    // taken here rather than by a caller.
    let allow: Vec<String> = match flag(args, "--allow") {
        Some(value) => value
            .split(',')
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect(),
        None => std::fs::read_to_string(root_dir.join("pipelight.toml"))
            .map(|text| {
                model::declared(&text)
                    .into_iter()
                    .filter(|pipeline| pipeline.touches_nora())
                    .map(|pipeline| pipeline.name)
                    .collect()
            })
            .unwrap_or_default(),
    };

    service::serve(service::Config {
        root: root_dir,
        pipelight: bin,
        allow,
        host,
        port,
    })?;
    Ok(0)
}
