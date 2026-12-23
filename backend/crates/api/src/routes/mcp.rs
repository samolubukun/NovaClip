use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use uuid::Uuid;
use crate::routes::youtube_studio::parse_json_block;
use crate::state::AppState;
use novaclip_worker::pipeline::edit;

pub fn mcp_router() -> Router<AppState> {
    Router::new()
        .route("/mcp", post(mcp_handler))
}

/// MCP (Model Context Protocol) JSON-RPC endpoint.
/// Enables Claude, ChatGPT, Cursor, and other MCP clients to control the NovaClip pipeline.
#[derive(Deserialize)]
struct McpRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    method: String,
    params: Option<Value>,
    id: Option<Value>,
}

/// Reject browser requests from unknown origins (guards against DNS rebinding).
fn origin_allowed(state: &AppState, headers: &HeaderMap) -> bool {
    match headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        None => true,
        Some(origin) => state.config.cors_origins.iter().any(|o| o == origin),
    }
}

async fn mcp_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<McpRequest>,
) -> Response {
    if !origin_allowed(&state, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Notifications carry no id and get no body.
    if req.id.is_none() && req.method.starts_with("notifications/") {
        return StatusCode::ACCEPTED.into_response();
    }
    let id = req.id.clone().unwrap_or(Value::Null);
    match dispatch(state, req).await {
        Ok(body) => body.into_response(),
        Err((_, Json(e))) => {
            Json(mcp_tool_error(id, e["error"].as_str().unwrap_or("Internal error"))).into_response()
        }
    }
}

async fn dispatch(
    state: AppState,
    req: McpRequest,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let id = req.id.unwrap_or(Value::Null);

    match req.method.as_str() {
        "initialize" => Ok(Json(mcp_response(id, json!({
            "protocolVersion": req.params.as_ref()
                .and_then(|p| p["protocolVersion"].as_str())
                .filter(|v| matches!(*v, "2024-11-05" | "2025-03-26" | "2025-06-18"))
                .unwrap_or("2025-03-26"),
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": "NovaClip MCP Server",
                "version": "1.0.0"
            }
        })))),

        "ping" => Ok(Json(mcp_response(id, json!({})))),

        "tools/list" => Ok(Json(mcp_response(id, json!({
            "tools": [
                {
                    "name": "process_video",
                    "description": "Submit a video URL for clipping into viral shorts. Returns a task ID for status tracking.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "url": {"type": "string", "description": "YouTube URL or uploaded video path"},
                            "num_clips": {"type": "integer", "description": "Number of clips to extract (1-30)", "default": 5},
                            "aspect_ratio": {"type": "string", "enum": ["9:16", "1:1", "16:9", "original"], "default": "9:16"},
                            "add_subtitles": {"type": "boolean", "default": true},
                            "gemini_api_key": {"type": "string", "description": "Falls back to GEMINI_API_KEY"},
                            "deepgram_api_key": {"type": "string", "description": "Falls back to DEEPGRAM_API_KEY"}
                        },
                        "required": ["url"]
                    }
                },
                {
                    "name": "get_job_status",
                    "description": "Get the current status and progress of a processing job.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "job_id": {"type": "string", "description": "Task UUID"}
                        },
                        "required": ["job_id"]
                    }
                },
                {
                    "name": "list_clips",
                    "description": "List all generated clips for a task with their download URLs.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "job_id": {"type": "string", "description": "Task UUID"}
                        },
                        "required": ["job_id"]
                    }
                },
                {
                    "name": "get_quota",
                    "description": "Return the current number of tasks in the system (simple quota check).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {}
                    }
                },
                {
                    "name": "add_subtitles",
                    "description": "Restyle a clip's captions (style, position, font, color). Replaces the existing captions.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "job_id": {"type": "string", "description": "Task UUID"},
                            "clip_id": {"type": "string", "description": "Clip UUID (from list_clips)"},
                            "clip_index": {"type": "integer", "description": "0-based clip index within the job (used when clip_id is omitted)", "default": 0},
                            "style": {"type": "string", "enum": ["classic", "karaoke"], "description": "Subtitle style", "default": "classic"},
                            "position": {"type": "string", "enum": ["top", "middle", "bottom"], "description": "Caption position on screen", "default": "bottom"},
                            "font_size": {"type": "integer", "description": "Caption font size in pixels", "default": 48},
                            "font_family": {"type": "string", "default": "THEBOLDFONT"},
                            "font_color": {"type": "string", "description": "Hex color like #FFFFFF", "default": "#FFFFFF"},
                            "highlight_color": {"type": "string", "description": "Hex accent color, used as the caption color in karaoke style", "default": "#FFFF00"},
                            "uppercase": {"type": "boolean", "default": false}
                        },
                        "required": ["job_id"]
                    }
                },
                {
                    "name": "publish_clip",
                    "description": "Publish a generated clip to social platforms via Upload-Post (YouTube, TikTok, Instagram).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "job_id": {"type": "string", "description": "Task UUID"},
                            "clip_id": {"type": "string", "description": "Clip UUID (from list_clips)"},
                            "clip_index": {"type": "integer", "description": "0-based clip index within the job (used when clip_id is omitted)", "default": 0},
                            "api_key": {"type": "string", "description": "Upload-Post API key (falls back to UPLOADPOST_API_KEY env)"},
                            "profile": {"type": "string", "description": "Upload-Post profile username (auto-resolved if omitted)"},
                            "platforms": {"type": "array", "items": {"type": "string", "enum": ["tiktok", "instagram", "youtube"]}, "description": "Target platforms", "default": ["youtube"]},
                            "title": {"type": "string", "description": "Video title (defaults to the clip hook title)"},
                            "description": {"type": "string", "description": "Video description (defaults to the clip transcript)"}
                        },
                        "required": ["job_id"]
                    }
                },
                {
                    "name": "create_shorts_video",
                    "description": "Create an AI Shorts (text-to-video) task — NovaClip renders a vertical short with an AI actor, B-roll and music from a script.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "script": {"type": "string", "description": "The full script/narration for the short"},
                            "duration": {"type": "integer", "description": "Target duration in seconds", "default": 30},
                            "voice": {"type": "string", "description": "TTS voice ID", "default": "aura-asteria-en"},
                            "tts_provider": {"type": "string", "enum": ["elevenlabs", "deepgram-aura", "edge"], "default": "deepgram-aura"},
                            "bg_music": {"type": "string", "description": "Background music style", "default": "none"},
                            "subtitle_style": {"type": "string", "default": "bold"},
                            "cost_mode": {"type": "string", "enum": ["low", "premium"], "default": "low"},
                            "actor_description": {"type": "string", "description": "Description of the AI actor/presenter"},
                            "product_description": {"type": "string", "description": "Product/topic context for the short"},
                            "publish": {"type": "boolean", "description": "Auto-publish to YouTube after render via Upload-Post", "default": false},
                            "uploadpost_profile": {"type": "string", "description": "Upload-Post profile for auto-publish"},
                            "gemini_api_key": {"type": "string"},
                            "wavespeed_api_key": {"type": "string"},
                            "uploadpost_api_key": {"type": "string"}
                        },
                        "required": ["script"]
                    }
                },
                {
                    "name": "run_ai_edit",
                    "description": "Run an agentic NovaEdit instruction against a task's clips (trim, reframe, change captions, translate captions, boost originality, merge, delete).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "job_id": {"type": "string", "description": "Task UUID"},
                            "instruction": {"type": "string", "description": "Natural-language edit instruction, e.g. 'trim the first clip'"},
                            "clip_ids": {"type": "array", "items": {"type": "string"}, "description": "Clip UUIDs to make available for editing (defaults to all clips)"},
                            "api_key": {"type": "string", "description": "Gemini API key"}
                        },
                        "required": ["job_id", "instruction"]
                    }
                },
                {
                    "name": "cancel_task",
                    "description": "Cancel a running task.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "job_id": {"type": "string", "description": "Task UUID"}
                        },
                        "required": ["job_id"]
                    }
                },
                {
                    "name": "resume_task",
                    "description": "Re-queue a cancelled or failed task.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "job_id": {"type": "string", "description": "Task UUID"}
                        },
                        "required": ["job_id"]
                    }
                },
                {
                    "name": "trim_clip",
                    "description": "Trim a clip by removing seconds from the start and/or end (re-encodes the clip).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "job_id": {"type": "string", "description": "Task UUID"},
                            "clip_id": {"type": "string", "description": "Clip UUID (from list_clips)"},
                            "clip_index": {"type": "integer", "description": "0-based clip index (used when clip_id is omitted)", "default": 0},
                            "start_offset": {"type": "number", "description": "Seconds to remove from the start", "default": 0},
                            "end_offset": {"type": "number", "description": "Seconds to remove from the end", "default": 0}
                        },
                        "required": ["job_id"]
                    }
                },
                {
                    "name": "delete_clip",
                    "description": "Delete a clip from a task.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "job_id": {"type": "string", "description": "Task UUID"},
                            "clip_id": {"type": "string", "description": "Clip UUID (from list_clips)"},
                            "clip_index": {"type": "integer", "description": "0-based clip index (used when clip_id is omitted)", "default": 0}
                        },
                        "required": ["job_id"]
                    }
                },
                {
                    "name": "generate_titles",
                    "description": "Generate viral YouTube title ideas from a topic or transcript.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "topic": {"type": "string", "description": "Video topic"},
                            "transcript": {"type": "string", "description": "Video transcript (optional)"},
                            "tone": {"type": "string", "enum": ["viral", "educational", "story", "controversial", "listicle"], "default": "viral"},
                            "count": {"type": "integer", "default": 10},
                            "api_key": {"type": "string", "description": "Gemini API key"}
                        },
                        "required": []
                    }
                },
                {
                    "name": "generate_description",
                    "description": "Generate a YouTube video description with chapter timestamps from a topic or transcript.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "topic": {"type": "string", "description": "Video topic"},
                            "transcript": {"type": "string", "description": "Video transcript (optional)"},
                            "api_key": {"type": "string", "description": "Gemini API key"}
                        },
                        "required": []
                    }
                },
                {
                    "name": "generate_thumbnail",
                    "description": "Generate YouTube thumbnail image(s) with a Gemini image model. Returns base64 data URLs.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "title": {"type": "string", "description": "Video title"},
                            "style": {"type": "string", "enum": ["viral", "comparison", "text", "minimal", "step"], "default": "viral"},
                            "count": {"type": "integer", "description": "Number of variants (1-4)", "default": 1},
                            "extra_prompt": {"type": "string", "description": "Mandatory extra instructions"},
                            "video_context": {"type": "string", "description": "Transcript or summary of the video"},
                            "face_image_b64": {"type": "string", "description": "Base64 face image to feature on the thumbnail"},
                            "bg_image_b64": {"type": "string", "description": "Base64 background image"},
                            "image_model": {"type": "string", "description": "Gemini image model ID (default gemini-3.1-flash-image-preview; overrides llm_provider)"},
                            "llm_provider": {"type": "string", "description": "Deprecated alias for image_model — prefer image_model"},
                            "api_key": {"type": "string", "description": "Gemini API key"}
                        },
                        "required": ["title"]
                    }
                }
            ]
        })))),

        "tools/call" => {
            let params = req.params.unwrap_or(json!({}));
            let tool_name = params["name"].as_str().unwrap_or("");
            let empty_args = json!({});
            let args = params.get("arguments").unwrap_or(&empty_args);

            match tool_name {
                "process_video" => {
                    let url = args["url"].as_str().unwrap_or("");
                    if url.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "url is required")));
                    }
                    let num_clips = args["num_clips"].as_i64().unwrap_or(5).clamp(1, 30) as i32;
                    let aspect_ratio = match args["aspect_ratio"].as_str().unwrap_or("9:16") {
                        "1:1" | "16:9" | "original" => args["aspect_ratio"].as_str().unwrap(),
                        _ => "9:16",
                    };
                    let add_subtitles = args["add_subtitles"].as_bool().unwrap_or(true);

                    let task_id = Uuid::new_v4();
                    let source_type = if url.contains("youtube.com") || url.contains("youtu.be") { "youtube" }
                        else if url.starts_with("upload://") { "upload" }
                        else { "video_url" };

                    sqlx::query(
                        r#"INSERT INTO tasks (id, source_url, source_type, aspect_ratio, num_clips,
                           font_family, font_size, font_color, caption_template, add_subtitles,
                           processing_mode, stt_provider, auto_vertical_reframe, reframe_preset,
                           gemini_api_key, deepgram_api_key)
                           VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"#
                    )
                    .bind(task_id.to_string())
                    .bind(url)
                    .bind(source_type)
                    .bind(aspect_ratio)
                    .bind(num_clips)
                    .bind("THEBOLDFONT")
                    .bind(32)
                    .bind("#FFFFFF")
                    .bind("default")
                    .bind(if add_subtitles { 1 } else { 0 })
                    .bind("fast")
                    .bind("deepgram")
                    .bind(0)
                    .bind("talking_head")
                    .bind(args["gemini_api_key"].as_str())
                    .bind(args["deepgram_api_key"].as_str())
                    .execute(&state.db)
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))))?;

                    state.job_tx.send(task_id).await.ok();

                    Ok(Json(mcp_tool_result(id, json!({
                        "task_id": task_id.to_string(),
                        "status": "queued",
                        "message": format!("Task created: {} clips at {}", num_clips, aspect_ratio)
                    }))))
                },

                "get_job_status" => {
                    let job_id = args["job_id"].as_str().unwrap_or("");
                    if job_id.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "job_id is required")));
                    }
                    let task = sqlx::query_as::<_, novaclip_db::Task>("SELECT * FROM tasks WHERE id = ?")
                        .bind(job_id)
                        .fetch_optional(&state.db)
                        .await
                        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))))?;

                    match task {
                        Some(t) => Ok(Json(mcp_tool_result(id, json!({
                            "status": t.status,
                            "progress": t.progress,
                            "message": t.progress_message,
                            "created_at": t.created_at,
                            "completed_at": t.completed_at,
                            "error": t.error_message,
                        })))),
                        None => Ok(Json(mcp_tool_error(id, &format!("Task {} not found", job_id)))),
                    }
                },

                "list_clips" => {
                    let job_id = args["job_id"].as_str().unwrap_or("");
                    if job_id.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "job_id is required")));
                    }
                    let clips = sqlx::query_as::<_, novaclip_db::GeneratedClip>(
                        "SELECT * FROM generated_clips WHERE task_id = ? ORDER BY clip_order ASC"
                    )
                    .bind(job_id)
                    .fetch_all(&state.db)
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))))?;

                    let clip_list: Vec<Value> = clips.iter().map(|c| json!({
                        "id": c.id,
                        "title": c.hook_title,
                        "duration": c.duration,
                        "start_time": c.start_time,
                        "end_time": c.end_time,
                        "hook_score": c.hook_score,
                        "virality_score": c.virality_score,
                        "file_path": c.file_path,
                        "url": format!("{}/tasks/{}/clips/{}/file", public_url(), c.task_id, c.id),
                    })).collect();

                    Ok(Json(mcp_tool_result(id, json!({
                        "clips": clip_list,
                        "count": clip_list.len(),
                    }))))
                },

                "get_quota" => {
                    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM tasks")
                        .fetch_one(&state.db)
                        .await
                        .unwrap_or((0,));

                    Ok(Json(mcp_tool_result(id, json!({
                        "total_tasks": count.0,
                    }))))
                },

                "add_subtitles" => {
                    let job_id = args["job_id"].as_str().unwrap_or("");
                    if job_id.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "job_id is required")));
                    }
                    let clip = match find_clip_for_args(&state, job_id, args).await {
                        Ok(c) => c,
                        Err(e) => return Ok(Json(mcp_tool_error(id, &e))),
                    };
                    let task = match edit::get_task(&state.db, job_id).await {
                        Ok(t) => t,
                        Err(e) => return Ok(Json(mcp_tool_error(id, &e.to_string()))),
                    };

                    let style = args["style"].as_str().unwrap_or("classic");
                    let position = args["position"].as_str().unwrap_or("bottom");
                    let options = edit::CaptionOptions {
                        template: Some("default".to_string()),
                        font_family: Some(args["font_family"].as_str().unwrap_or("THEBOLDFONT").to_string()),
                        font_size: Some(args["font_size"].as_i64().unwrap_or(48).clamp(12, 120) as i32),
                        font_color: Some(args["font_color"].as_str().unwrap_or("#FFFFFF").to_string()),
                        highlight_color: Some(args["highlight_color"].as_str().unwrap_or("#FFFF00").to_string()),
                        position_y_frac: Some(match position {
                            "top" => 0.15,
                            "middle" => 0.5,
                            _ => 0.80,
                        }),
                        uppercase: Some(args["uppercase"].as_bool().unwrap_or(false)),
                        word_pop: Some(style == "karaoke"),
                        ..Default::default()
                    };
                    match edit::recaption(&state.db, &task, &clip, options).await {
                        Ok(path) => Ok(Json(mcp_tool_result(id, json!({
                            "clip_id": clip.id,
                            "file_path": path.to_string_lossy(),
                            "style": style,
                            "position": position,
                        })))),
                        Err(e) => Ok(Json(mcp_tool_error(id, &e.to_string()))),
                    }
                },

                "publish_clip" => {
                    let job_id = args["job_id"].as_str().unwrap_or("");
                    if job_id.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "job_id is required")));
                    }

                    let api_key = args["api_key"].as_str().map(String::from)
                        .filter(|k| !k.is_empty())
                        .unwrap_or_else(|| std::env::var("UPLOADPOST_API_KEY").unwrap_or_default());
                    if api_key.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "Missing Upload-Post API key (pass api_key or set UPLOADPOST_API_KEY)")));
                    }

                    let clips = sqlx::query_as::<_, novaclip_db::GeneratedClip>(
                        "SELECT * FROM generated_clips WHERE task_id = ? ORDER BY clip_order ASC"
                    )
                    .bind(job_id)
                    .fetch_all(&state.db)
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))))?;

                    let clip = match args["clip_id"].as_str().filter(|s| !s.is_empty()) {
                        Some(cid) => clips.iter().find(|c| c.id == cid),
                        None => clips.get(args["clip_index"].as_i64().unwrap_or(0) as usize),
                    };
                    let Some(clip) = clip else {
                        return Ok(Json(mcp_tool_error(id, "Clip not found for this job")));
                    };

                    let src = std::path::PathBuf::from(&clip.file_path);
                    if !src.exists() {
                        return Ok(Json(mcp_tool_error(id, &format!("Clip file not found on disk: {}", clip.file_path))));
                    }

                    let platforms = args["platforms"].as_array()
                        .map(|a| a.iter().filter_map(|v| v.as_str()).filter(|p| *p == "youtube" || *p == "tiktok" || *p == "instagram").map(String::from).collect::<Vec<_>>())
                        .unwrap_or_else(|| vec!["youtube".to_string()]);
                    if platforms.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "No supported platforms requested (youtube, tiktok, instagram)")));
                    }

                    let title = args["title"].as_str().map(String::from)
                        .filter(|t| !t.is_empty())
                        .or_else(|| clip.hook_title.clone())
                        .unwrap_or_else(|| "NovaClip Short".to_string());
                    let description = args["description"].as_str().map(String::from)
                        .filter(|d| !d.is_empty())
                        .or_else(|| clip.transcript_text.clone())
                        .unwrap_or_default();

                    let profile = match args["profile"].as_str().filter(|p| !p.is_empty()) {
                        Some(p) => p.to_string(),
                        None => match novaclip_worker::pipeline::uploadpost::resolve_profile(&api_key).await {
                            Ok(p) => p,
                            Err(e) => return Ok(Json(mcp_tool_error(id, &format!("Failed to resolve Upload-Post profile: {}", e)))),
                        },
                    };

                    match novaclip_worker::pipeline::uploadpost::publish_video(&api_key, &profile, &src, &title, &description, &platforms).await {
                        Ok(body) => Ok(Json(mcp_tool_result(id, json!({
                            "clip_id": clip.id,
                            "title": title,
                            "profile": profile,
                            "platforms": platforms,
                            "response": body,
                        })))),
                        Err(e) => Ok(Json(mcp_tool_error(id, &format!("Publish failed: {}", e)))),
                    }
                },

                "create_shorts_video" => {
                    let script = args["script"].as_str().unwrap_or("");
                    if script.trim().is_empty() {
                        return Ok(Json(mcp_tool_error(id, "script is required")));
                    }

                    let duration = args["duration"].as_i64().unwrap_or(30).clamp(5, 120) as i32;
                    let cost_mode = match args["cost_mode"].as_str().unwrap_or("low") {
                        "premium" => "premium",
                        _ => "low",
                    };
                    let tts_provider = args["tts_provider"].as_str().unwrap_or("deepgram-aura").to_string();
                    let voice = args["voice"].as_str().unwrap_or("aura-asteria-en").to_string();
                    let bg_music = args["bg_music"].as_str().unwrap_or("none").to_string();
                    let subtitle_style = args["subtitle_style"].as_str().unwrap_or("bold").to_string();
                    let actor_description = args["actor_description"].as_str().unwrap_or("").to_string();
                    let product_description = args["product_description"].as_str().unwrap_or("").to_string();
                    let publish = args["publish"].as_bool().unwrap_or(false);
                    let uploadpost_profile = args["uploadpost_profile"].as_str().unwrap_or("").to_string();

                    // Only keys the caller passed are stored; the worker reads the environment itself.
                    let gemini_key = args["gemini_api_key"].as_str().unwrap_or("").to_string();
                    let wavespeed_key = args["wavespeed_api_key"].as_str().unwrap_or("").to_string();
                    let uploadpost_key = args["uploadpost_api_key"].as_str().unwrap_or("").to_string();
                    let llm_provider = args["llm_provider"].as_str().filter(|m| !m.is_empty())
                        .unwrap_or("gemini-3.1-flash-lite").to_string();

                    let studio_payload = json!({
                        "script": script.trim(),
                        "mode": "ai-shorts",
                        "aspect_ratio": "9:16",
                        "llm_provider": llm_provider,
                        "tts_provider": tts_provider,
                        "voice": voice,
                        "duration": duration,
                        "subtitle_style": subtitle_style,
                        "bg_music": bg_music,
                        "shorts_payload": {
                            "cost_mode": cost_mode,
                            "actor_source": "mcp",
                            "actor_description": actor_description,
                            "product_description": product_description,
                            "publish": publish,
                            "uploadpost_profile": uploadpost_profile,
                        },
                        "api_keys": {
                            "gemini_key": gemini_key,
                            "deepgram_key": "",
                            "openrouter_key": "",
                            "elevenlabs_key": "",
                            "pexels_key": "",
                            "pixabay_key": "",
                            "wavespeed_key": wavespeed_key,
                            "uploadpost_key": uploadpost_key,
                        }
                    });

                    let task_id = Uuid::new_v4();
                    let payload_json = serde_json::to_string(&studio_payload).unwrap_or_default();

                    sqlx::query(
                        r#"INSERT INTO tasks
                           (id, source_url, source_title, source_type, aspect_ratio, num_clips, font_family, font_size,
                            font_color, caption_template, add_subtitles, include_broll, processing_mode,
                            cut_long_pauses, pause_threshold_ms, remove_filler_words, filtered_words,
                            gemini_api_key, deepgram_api_key, openrouter_api_key, stt_provider, auto_vertical_reframe, reframe_preset,
                            reframe_frame_skip, reframe_layout, speaker_active_switch, split_divider,
                            originality_boost, translate_language, giphy_api_key,
                            studio_payload, highlight_color, caption_animation, auto_emojis,
                            watermark_position, watermark_opacity, novaedit_payload, llm_provider, repurpose_payload)
                           VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"#
                    )
                    .bind(task_id.to_string())
                    .bind("studio://ai-shorts")
                    .bind("AI Shorts")
                    .bind("studio")
                    .bind("9:16")
                    .bind(1i32)
                    .bind("THEBOLDFONT")
                    .bind(28i32)
                    .bind("#FFFFFF")
                    .bind("default")
                    .bind(1i32)
                    .bind(0i32)
                    .bind("fast")
                    .bind(0i32)
                    .bind(900i32)
                    .bind(0i32)
                    .bind("[]")
                    .bind(&gemini_key)
                    .bind("")
                    .bind("")
                    .bind("deepgram")
                    .bind(0i32)
                    .bind("talking_head")
                    .bind(1i32)
                    .bind("single")
                    .bind(0i32)
                    .bind(0i32)
                    .bind("none")
                    .bind("")
                    .bind(Option::<String>::None)
                    .bind(Some(payload_json))
                    .bind("#22d3ee")
                    .bind("word_pop")
                    .bind(1i32)
                    .bind("top_right")
                    .bind(0.8f64)
                    .bind(Option::<String>::None)
                    .bind(&llm_provider)
                    .bind(Option::<String>::None)
                    .execute(&state.db)
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))))?;

                    state.job_tx.send(task_id).await.ok();

                    Ok(Json(mcp_tool_result(id, json!({
                        "task_id": task_id.to_string(),
                        "status": "queued",
                        "message": "AI Shorts task created and queued"
                    }))))
                },

                "run_ai_edit" => {
                    let job_id = args["job_id"].as_str().unwrap_or("");
                    if job_id.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "job_id is required")));
                    }
                    let instruction = args["instruction"].as_str().unwrap_or("");
                    if instruction.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "instruction is required")));
                    }
                    let task_id = match Uuid::parse_str(job_id) {
                        Ok(u) => u,
                        Err(_) => return Ok(Json(mcp_tool_error(id, "job_id must be a valid UUID"))),
                    };

                    let clip_ids: Vec<Uuid> = match args["clip_ids"] {
                        Value::Array(ref arr) => arr.iter()
                            .filter_map(|v| v.as_str())
                            .filter_map(|s| Uuid::parse_str(s).ok())
                            .collect(),
                        _ => {
                            let clips = sqlx::query_as::<_, novaclip_db::GeneratedClip>(
                                "SELECT * FROM generated_clips WHERE task_id = ? ORDER BY clip_order ASC"
                            )
                            .bind(job_id)
                            .fetch_all(&state.db)
                            .await
                            .unwrap_or_default();
                            clips.iter().filter_map(|c| Uuid::parse_str(&c.id).ok()).collect()
                        }
                    };
                    if clip_ids.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "No clips found for this job")));
                    }

                    let api_key = args["api_key"].as_str().map(String::from);
                    match crate::routes::ai_edit::execute_ai_edit(&state, &task_id, clip_ids, instruction.to_string(), api_key).await {
                        Ok(Json(v)) => Ok(Json(mcp_tool_result(id, v))),
                        Err((_, Json(e))) => Ok(Json(mcp_tool_error(id, e["error"].as_str().unwrap_or("AI edit failed")))),
                    }
                },

                "cancel_task" => {
                    let job_id = args["job_id"].as_str().unwrap_or("");
                    if job_id.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "job_id is required")));
                    }
                    let done = sqlx::query(
                        "UPDATE tasks SET cancel_requested = 1, status = 'cancelled', progress_message = 'Cancelled via MCP', updated_at = datetime('now') WHERE id = ? AND status IN ('queued', 'processing', 'awaiting_approval')"
                    )
                    .bind(job_id)
                    .execute(&state.db)
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))))?;
                    if done.rows_affected() == 0 {
                        return Ok(Json(mcp_tool_error(id, "No queued or running task with that id")));
                    }
                    Ok(Json(mcp_tool_result(id, json!({
                        "job_id": job_id,
                        "status": "cancelled"
                    }))))
                },

                "resume_task" => {
                    let job_id = args["job_id"].as_str().unwrap_or("");
                    if job_id.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "job_id is required")));
                    }
                    let task = sqlx::query_as::<_, novaclip_db::Task>("SELECT * FROM tasks WHERE id = ?")
                        .bind(job_id)
                        .fetch_optional(&state.db)
                        .await
                        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))))?;
                    let Some(task) = task else {
                        return Ok(Json(mcp_tool_error(id, &format!("Task {} not found", job_id))));
                    };
                    if task.status == "queued" || task.status == "processing" {
                        return Ok(Json(mcp_tool_error(id, "Task is already running")));
                    }
                    sqlx::query(
                        "UPDATE tasks SET status = 'queued', cancel_requested = 0, progress = 0, progress_message = 'Re-queued via MCP', updated_at = datetime('now') WHERE id = ?"
                    )
                    .bind(job_id)
                    .execute(&state.db)
                    .await
                    .ok();
                    if let Ok(parsed) = Uuid::parse_str(job_id) {
                        state.job_tx.send(parsed).await.ok();
                    }
                    Ok(Json(mcp_tool_result(id, json!({
                        "job_id": job_id,
                        "status": "queued"
                    }))))
                },

                "trim_clip" => {
                    let job_id = args["job_id"].as_str().unwrap_or("");
                    if job_id.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "job_id is required")));
                    }
                    let clip = match find_clip_for_args(&state, job_id, args).await {
                        Ok(c) => c,
                        Err(e) => return Ok(Json(mcp_tool_error(id, &e))),
                    };
                    let start_offset = args["start_offset"].as_f64().unwrap_or(0.0);
                    let end_offset = args["end_offset"].as_f64().unwrap_or(0.0);
                    match edit::trim(&state.db, &clip, start_offset, end_offset).await {
                        Ok((duration, path)) => Ok(Json(mcp_tool_result(id, json!({
                            "clip_id": clip.id,
                            "duration": duration,
                            "file_path": path.to_string_lossy(),
                        })))),
                        Err(e) => Ok(Json(mcp_tool_error(id, &e.to_string()))),
                    }
                },

                "delete_clip" => {
                    let job_id = args["job_id"].as_str().unwrap_or("");
                    if job_id.is_empty() {
                        return Ok(Json(mcp_tool_error(id, "job_id is required")));
                    }
                    let clip = match find_clip_for_args(&state, job_id, args).await {
                        Ok(c) => c,
                        Err(e) => return Ok(Json(mcp_tool_error(id, &e))),
                    };
                    sqlx::query("DELETE FROM generated_clips WHERE id = ? AND task_id = ?")
                        .bind(&clip.id)
                        .bind(job_id)
                        .execute(&state.db)
                        .await
                        .ok();
                    Ok(Json(mcp_tool_result(id, json!({
                        "clip_id": clip.id,
                        "status": "deleted"
                    }))))
                },

                "generate_titles" => {
                    let topic = args["topic"].as_str().unwrap_or("");
                    let transcript = args["transcript"].as_str().unwrap_or("");
                    if topic.trim().is_empty() && transcript.trim().is_empty() {
                        return Ok(Json(mcp_tool_error(id, "topic or transcript is required")));
                    }
                    let api_key = match mcp_gemini_key(args) {
                        Ok(k) => k,
                        Err(e) => return Ok(Json(mcp_tool_error(id, &e))),
                    };
                    let model = mcp_text_model(args);

                    let tone_desc = match args["tone"].as_str().unwrap_or("viral") {
                        "educational" => "educational how-to style",
                        "story" => "story-driven curiosity gap style",
                        "controversial" => "controversial debate-sparking style",
                        "listicle" => "listicle top-N style",
                        _ => "viral clickbaity style",
                    };
                    let count = args["count"].as_i64().unwrap_or(10).clamp(5, 20) as usize;

                    let mut context = String::new();
                    if !transcript.trim().is_empty() {
                        context.push_str(&format!("TRANSCRIPT:\n{}\n", transcript));
                    }
                    if !topic.trim().is_empty() {
                        context.push_str(&format!("VIDEO TOPIC: {}\n", topic));
                    }

                    let prompt = format!(
                        "You are a YouTube title expert who creates viral, click-worthy titles.\n\n\
                         Analyze the video and its transcript, then suggest {} YouTube titles that would maximize CTR.\n\n\
                         {}\n\
                         RULES:\n\
                         - Titles must be under 70 characters\n\
                         - Use power words, curiosity gaps, and emotional triggers\n\
                         - Mix styles: how-to, listicle, story-driven, controversial, question-based ({})\n\
                         - Make them specific to the actual content, not generic\n\
                         - Titles should be in the SAME LANGUAGE as the video\n\n\
                         Also provide a brief summary of the video content (2-3 sentences), and pick the TOP 2 most recommended titles with concise reasons (0-based index).\n\n\
                         OUTPUT JSON: {{\"titles\": [\"title1\", ...], \"transcript_summary\": \"Brief summary...\", \"language\": \"...\", \"recommended\": [{{\"index\": 0, \"reason\": \"...\"}}]}}",
                        count, context, tone_desc
                    );

                    let text = gemini_text(&api_key, &model, "You are a YouTube title optimization expert. Return ONLY valid JSON.", &prompt, 4096, 0.8).await
                        .map_err(|e| (StatusCode::BAD_GATEWAY, Json(json!({"error": e}))))?;
                    let mut result = parse_json_block(&text)
                        .map_err(|e| (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Parse error: {}", e)}))))?;
                    if let Some(titles) = result.get_mut("titles").and_then(|t| t.as_array_mut()) {
                        titles.truncate(count);
                    }
                    Ok(Json(mcp_tool_result(id, result)))
                },

                "generate_description" => {
                    let topic = args["topic"].as_str().unwrap_or("");
                    let transcript = args["transcript"].as_str().unwrap_or("");
                    if topic.trim().is_empty() && transcript.trim().is_empty() {
                        return Ok(Json(mcp_tool_error(id, "topic or transcript is required")));
                    }
                    let api_key = match mcp_gemini_key(args) {
                        Ok(k) => k,
                        Err(e) => return Ok(Json(mcp_tool_error(id, &e))),
                    };
                    let model = mcp_text_model(args);

                    let mut context = String::new();
                    if !transcript.trim().is_empty() {
                        context.push_str(&format!("TRANSCRIPT:\n{}\n", transcript));
                    }
                    if !topic.trim().is_empty() {
                        context.push_str(&format!("VIDEO TOPIC: {}\n", topic));
                    }

                    let prompt = format!(
                        "You are a YouTube SEO expert. Generate a complete YouTube video description with chapter markers.\n\n\
                         VIDEO REFERENCE:\n{}\n\
                         REQUIREMENTS:\n\
                         1. Start with a compelling 2-3 sentence summary hook\n\
                         2. Add relevant CTAs (subscribe, like, comment)\n\
                         3. Generate YouTube CHAPTERS: first chapter MUST start at 0:00, minimum 3 chapters, each at least 10 seconds apart, concise descriptive titles\n\
                         4. Add 5-10 relevant hashtags at the end\n\
                         5. Keep the total description under 5000 characters\n\
                         6. Write the description in the SAME LANGUAGE as the video\n\n\
                         OUTPUT JSON: {{\"description\": \"full description text with formatting and chapters\", \"chapters\": [{{\"time\": \"0:00\", \"title\": \"Introduction\"}}]}}",
                        context
                    );

                    let text = gemini_text(&api_key, &model, "You are a YouTube SEO and description expert. Return ONLY valid JSON.", &prompt, 4096, 0.6).await
                        .map_err(|e| (StatusCode::BAD_GATEWAY, Json(json!({"error": e}))))?;
                    let result = parse_json_block(&text)
                        .map_err(|e| (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Parse error: {}", e)}))))?;
                    Ok(Json(mcp_tool_result(id, result)))
                },

                "generate_thumbnail" => {
                    let title = args["title"].as_str().unwrap_or("");
                    if title.trim().is_empty() {
                        return Ok(Json(mcp_tool_error(id, "title is required")));
                    }
                    let api_key = match mcp_gemini_key(args) {
                        Ok(k) => k,
                        Err(e) => return Ok(Json(mcp_tool_error(id, &e))),
                    };
                    let image_model = args["image_model"].as_str()
                        .filter(|m| !m.is_empty())
                        .or_else(|| args["llm_provider"].as_str().filter(|m| !m.is_empty()))
                        .map(String::from)
                        .unwrap_or_else(|| {
                            std::env::var("GEMINI_THUMBNAIL_MODEL").unwrap_or_else(|_| "gemini-3.1-flash-image-preview".into())
                        });

                    let count = args["count"].as_i64().unwrap_or(1).clamp(1, 4) as usize;
                    let style = args["style"].as_str().unwrap_or("viral");
                    let video_context = args["video_context"].as_str().unwrap_or("");
                    let extra_prompt = args["extra_prompt"].as_str().unwrap_or("");
                    let face_b64 = args["face_image_b64"].as_str().unwrap_or("");
                    let bg_b64 = args["bg_image_b64"].as_str().unwrap_or("");

                    let style_prompt = match style {
                        "comparison" => "before/after split comparison thumbnail style",
                        "text" => "bold text overlay with high contrast",
                        "minimal" => "clean minimal design with one focal element",
                        "step" => "numbered step-by-step layout",
                        _ => "viral YouTube reaction-style thumbnail with face and bold text",
                    };

                    let mut prompt = format!(
                        "Generate a professional, eye-catching YouTube thumbnail image.\n\n\
                         VIDEO TITLE (for reference — do NOT put the full title on the thumbnail): \"{}\"\n\n",
                        title
                    );
                    if !video_context.trim().is_empty() {
                        prompt.push_str(&format!("VIDEO CONTEXT:\n{}\n\n", video_context));
                    }
                    prompt.push_str(
                        "TEXT ON THE THUMBNAIL:\n- Create a SHORT visual hook: 1 to 5 words maximum\n- It should COMPLEMENT the title, not repeat it\n- Use ALL CAPS, split into 2-3 lines\n",
                    );
                    if !extra_prompt.trim().is_empty() {
                        prompt.push_str(&format!("MANDATORY USER INSTRUCTIONS (override default behavior):\n{}\n\n", extra_prompt));
                    }
                    prompt.push_str(&format!(
                        "DESIGN REQUIREMENTS:\n- {}\n- Large bold high-contrast text, vibrant colors, clean composition, no clutter, no watermark, exactly 16:9.",
                        style_prompt
                    ));
                    if !face_b64.is_empty() {
                        prompt.push_str("\n- Include the provided face/person prominently with an exaggerated expression (surprise, excitement, shock)");
                    }
                    if !bg_b64.is_empty() {
                        prompt.push_str("\n- Use the provided background image as the base/backdrop");
                    }

                    let client = reqwest::Client::new();
                    let mut thumbnails: Vec<Value> = Vec::new();

                    for i in 0..count {
                        let mut parts: Vec<Value> = Vec::new();
                        if !face_b64.is_empty() {
                            parts.push(json!({"inlineData": {"mimeType": "image/png", "data": face_b64}}));
                        }
                        if !bg_b64.is_empty() {
                            parts.push(json!({"inlineData": {"mimeType": "image/png", "data": bg_b64}}));
                        }
                        parts.push(json!({"text": prompt}));

                        let body = json!({
                            "systemInstruction": {"parts": [{"text": "You are a YouTube thumbnail designer. Return the image AND a short JSON block with the design rationale."}]},
                            "contents": [{"role": "user", "parts": parts}],
                            "generationConfig": {
                                "temperature": 0.7,
                                "maxOutputTokens": 1024,
                                "responseModalities": ["TEXT", "IMAGE"],
                                "imageConfig": {"aspectRatio": "16:9", "imageSize": "2K"}
                            }
                        });
                        let url = format!("https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent", image_model);
                        let resp = client.post(&url).header("x-goog-api-key", &*api_key).json(&body)
                            .timeout(Duration::from_secs(90))
                            .send().await
                            .map_err(|e| (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Gemini error: {}", e)}))))?;

                        let response_parts = resp.json::<Value>().await
                            .ok().and_then(|r| r.pointer("/candidates/0/content/parts").and_then(|v| v.as_array()).cloned())
                            .ok_or_else(|| (StatusCode::BAD_GATEWAY, Json(json!({"error": "Empty Gemini response"}))))?;

                        let mut text_out = String::new();
                        let mut image_b64 = String::new();
                        let mut mime = "image/png".to_string();
                        for part in response_parts {
                            if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                                text_out = t.to_string();
                            }
                            if let Some(inline) = part.get("inlineData") {
                                if let Some(d) = inline.get("data").and_then(|v| v.as_str()) {
                                    image_b64 = d.to_string();
                                }
                                if let Some(m) = inline.get("mimeType").and_then(|v| v.as_str()) {
                                    mime = m.to_string();
                                }
                            }
                        }
                        if image_b64.is_empty() {
                            return Ok(Json(mcp_tool_error(id, &format!("Gemini returned no image for variant {} — the model '{}' cannot generate images", i + 1, image_model))));
                        }
                        let doc = parse_json_block(&text_out).unwrap_or_else(|_| json!({"prompt": text_out}));
                        thumbnails.push(json!({
                            "index": i,
                            "image_url": format!("data:{};base64,{}", mime, image_b64),
                            "mime_type": mime,
                            "prompt": doc.get("prompt").and_then(|v| v.as_str()).unwrap_or(""),
                        }));
                    }

                    let mut content = vec![json!({
                        "type": "text",
                        "text": format!("{} thumbnail(s) generated", thumbnails.len())
                    })];
                    for t in &thumbnails {
                        let data = t["image_url"].as_str().and_then(|u| u.split_once(',')).map(|(_, d)| d);
                        content.push(json!({"type": "image", "data": data, "mimeType": t["mime_type"]}));
                    }
                    Ok(Json(mcp_response(id, json!({ "content": content }))))
                },

                _ => Ok(Json(mcp_tool_error(id, &format!("Unknown tool: {}", tool_name)))),
            }
        },

        _ => Ok(Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {}", req.method)
            }
        }))),
    }
}

fn mcp_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn mcp_tool_result(id: Value, content: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{
                "type": "text",
                "text": content.to_string()
            }]
        }
    })
}

fn mcp_tool_error(id: Value, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{
                "type": "text",
                "text": format!("Error: {}", message)
            }],
            "isError": true
        }
    })
}

/// Base address clients can use to download clips.
fn public_url() -> String {
    std::env::var("PUBLIC_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .map(|u| u.trim_end_matches('/').to_string())
        .unwrap_or_else(|| format!("http://localhost:{}", std::env::var("PORT").unwrap_or_else(|_| "8000".into())))
}

/// Resolve a clip for a job by `clip_id` (preferred) or 0-based `clip_index`.
async fn find_clip_for_args(
    state: &AppState,
    job_id: &str,
    args: &Value,
) -> Result<novaclip_db::GeneratedClip, String> {
    let clips = sqlx::query_as::<_, novaclip_db::GeneratedClip>(
        "SELECT * FROM generated_clips WHERE task_id = ? ORDER BY clip_order ASC"
    )
    .bind(job_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| format!("DB error: {}", e))?;

    match args.get("clip_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        Some(cid) => clips.into_iter().find(|c| c.id == cid),
        None => clips.into_iter().nth(args.get("clip_index").and_then(|v| v.as_i64()).unwrap_or(0) as usize),
    }
    .ok_or_else(|| "Clip not found for this job".to_string())
}

/// Resolve a Gemini API key from `api_key` arg or GEMINI_API_KEY env.
fn mcp_gemini_key(args: &Value) -> Result<String, String> {
    args.get("api_key")
        .and_then(|v| v.as_str())
        .map(String::from)
        .filter(|k| !k.is_empty())
        .or_else(|| std::env::var("GEMINI_API_KEY").ok().filter(|k| !k.is_empty()))
        .ok_or_else(|| "Missing Gemini API key (pass api_key or set GEMINI_API_KEY)".to_string())
}

/// Resolve the text model from `llm_provider` arg, GEMINI_MODEL env, or default.
fn mcp_text_model(args: &Value) -> String {
    args.get("llm_provider")
        .and_then(|v| v.as_str())
        .filter(|m| !m.is_empty())
        .map(String::from)
        .unwrap_or_else(|| std::env::var("GEMINI_MODEL").unwrap_or_else(|_| "gemini-3.1-flash-lite".to_string()))
}

/// Run a single Gemini text generation request, returning the raw JSON-ish text.
async fn gemini_text(
    api_key: &str,
    model: &str,
    system: &str,
    prompt: &str,
    max_tokens: u32,
    temperature: f64,
) -> Result<String, String> {
    let body = json!({
        "systemInstruction": {"parts": [{"text": system}]},
        "contents": [{"role": "user", "parts": [{"text": prompt}]}],
        "generationConfig": {
            "responseMimeType": "application/json",
            "maxOutputTokens": max_tokens,
            "temperature": temperature
        }
    });
    let url = format!("https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent", model);
    let resp = reqwest::Client::new()
        .post(&url).header("x-goog-api-key", &*api_key)
        .json(&body)
        .timeout(Duration::from_secs(120))
        .send()
        .await
        .map_err(|e| format!("Gemini request failed: {}", e))?;

    let status = resp.status();
    let parsed = resp.json::<Value>().await
        .map_err(|e| format!("Gemini response parse failed: {}", e))?;

    if !status.is_success() {
        let msg = parsed.pointer("/error/message")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown Gemini error");
        return Err(format!("Gemini API error ({}): {}", status, msg));
    }

    parsed.pointer("/candidates/0/content/parts/0/text")
        .and_then(|v| v.as_str())
        .map(|t| t.to_string())
        .ok_or_else(|| "Gemini returned no text output".to_string())
}
