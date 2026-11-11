use actix_web::{get, web, HttpResponse};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// Blackboard data structure
#[derive(Serialize, Deserialize, Clone)]
pub struct Blackboard {
    pub wing: String,
    pub room: String,
    pub board: String,
    pub content: String,
    pub tasks: Vec<Task>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Task {
    id: String,
    title: String,
    status: String,
    priority: String,
    wing: String,
    room: String,
    created: String,
    updated: String,
}

// Demo blackboard data
fn get_demo_blackboard() -> Blackboard {
    Blackboard {
        wing: "task-runner".to_string(),
        room: "task-runner-qos".to_string(),
        board: "qos-discovery".to_string(),
        content: "## QOS Task Planner - Five Tiers
- Tier 1: High Success Rate (>95%) - 2 models
- Tier 2: Medium Success Rate (75-95%) - 5 models
- Tier 3: Low Success Rate (50-75%) - 3 models
- Tier 4: Low Success Rate (25-50%) - 1 model
- Tier 5: Failed - 0 models"
            .to_string(),
        tasks: vec![
            Task {
                id: "qos-discovery-1".to_string(),
                title: "NVIDIA NIM Model Discovery".to_string(),
                status: "completed".to_string(),
                priority: "P1".to_string(),
                wing: "task-runner".to_string(),
                room: "task-runner-qos".to_string(),
                created: "2024-01-01".to_string(),
                updated: "2024-01-01".to_string(),
            },
            Task {
                id: "qos-discovery-2".to_string(),
                title: "Model Performance Testing".to_string(),
                status: "pending".to_string(),
                priority: "P2".to_string(),
                wing: "task-runner".to_string(),
                room: "task-runner-qos".to_string(),
                created: "2024-01-01".to_string(),
                updated: "2024-01-01".to_string(),
            },
        ],
    }
}

// Health endpoint
pub fn health() -> impl actix_web::Responder {
    HttpResponse::Ok().json(serde_json::json!({
        "status": "ok",
        "service": "blackboards",
        "version": "1.0.0",
    }))
}

// Tile start
pub async fn blackboard_tile_start() -> Result<HttpResponse, actix_web::Error> {
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "status": "started",
        "service": "blackboards",
        "message": "Blackboard tile started (demo mode)"
    })))
}

// Tile stop
pub async fn blackboard_tile_stop() -> Result<HttpResponse, actix_web::Error> {
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "status": "stopped",
        "service": "blackboards",
        "message": "Blackboard tile stopped (demo mode)"
    })))
}

// Tile health
pub async fn blackboard_health() -> Result<HttpResponse, actix_web::Error> {
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "status": "ok",
        "service": "blackboards",
        "version": "1.0.0",
    })))
}

// API health endpoint
pub async fn blackboards_health() -> Result<HttpResponse, actix_web::Error> {
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "status": "ok",
        "service": "blackboards",
        "version": "1.0.0",
    })))
}

// Create task handler
pub async fn create_task_handler(body: web::Json<serde_json::Value>) -> Result<HttpResponse, actix_web::Error> {
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "status": "ok",
        "message": "Task created"
    })))
}

// Blackboard tile status
pub async fn blackboard_tile_status() -> Result<HttpResponse, actix_web::Error> {
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "status": "ok",
        "service": "blackboards",
        "message": "Blackboard tile status (demo mode)"
    })))
}

// Blackboard tile page
pub async fn blackboard_tile() -> Result<HttpResponse, actix_web::Error> {
    let blackboard = get_demo_blackboard();

    let mut html = String::new();
    html.push_str(r#"<!DOCTYPE html>
<html>
<head>
    <meta charset="UTF-8">
    <title>Blackboard: "#);
    html.push_str(&format!("{}/{}/{}", blackboard.wing, blackboard.room, blackboard.board));
    html.push_str(r#"</title>
    <style>
        body {font-family: monospace; max-width: 800px; margin: 20px auto; padding: 20px; background: #0a0a0a; color: #0f0}
        h1 {color: #0f0; text-align: center}
        h2 {color: #0f0; border-bottom: 1px solid #0f0; padding-bottom: 4px}
        pre {background: #111; padding: 15px; border: 1px solid #0f0; white-space: pre-wrap; word-wrap: break-word}
        .task {margin: 10px 0; padding: 10px; border-left: 3px solid #0f0}
        .task.completed {opacity: 0.6}
        .task-header {font-weight: bold; color: #0f0}
        .task-status {display: inline-block; padding: 2px 8px; border-radius: 4px; margin-left: 10px}
        .status-completed {background-color: #0f0; color: #000}
        .status-pending {background-color: #ff0; color: #000}
        .status-running {background-color: #00f; color: #fff}
        .status-failed {background-color: #f00; color: #fff}
        .sidebar {float: left; width: 300px; margin-right: 20px}
        .content {overflow: hidden}
    </style>
</head>
<body>
    <h1>Blackboard: "#);
    html.push_str(&format!("{}/{}/{}", blackboard.wing, blackboard.room, blackboard.board));
    html.push_str(r#"</h1>
    <div class="sidebar">
        <h2>Tasks ("#);
    html.push_str(&blackboard.tasks.len().to_string());
    html.push_str(r#")</h2>
    <ul>
    "#);
    for task in &blackboard.tasks {
        html.push_str(&format!(
            "<li class=\"task {}\"><div class=\"task-header\">{}</div><div>{} / {}</li>",
            task.status, task.title, task.wing, task.room
        ));
    }
    html.push_str(r#"</ul>
    <div class="content">
        <h2>Task Summary</h2>
        <table border="1" style="border-color: #0f0; width: 100%;">
            <tr><th>ID</th><th>Title</th><th>wing</th><th>room</th><th>status</th><th>priority</th></tr>
        "#);
    for task in &blackboard.tasks {
        html.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            task.id, task.title, task.wing, task.room, task.status, task.priority
        ));
    }
    html.push_str(r#"</table>
    </div>
</body>
</html>"#);

    Ok(HttpResponse::Ok().content_type("text/html").body(html))
}