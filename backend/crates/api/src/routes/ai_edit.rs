use axum::{extract::{Path, State}, http::StatusCode, routing::post, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::state::AppState;
use novaclip_worker::pipeline::edit::{self, CaptionOptions, Translation};

pub fn ai_edit_router() -> Router<AppState> {
    Router::new().route("/tasks/{id}/ai-edit", post(ai_edit_handler))
}

const AI_EDIT_SYSTEM_PROMPT: &str = r##"You are an AI video editing assistant. Given a user instruction and available clip IDs, output a JSON object describing the action(s) to perform.

Available actions:
1. {"action": "trim", "clip_id": "<uuid>", "start_offset": <float>, "end_offset": <float>}
   - Trims the clip by removing start_offset seconds from beginning and end_offset seconds from end.
2. {"action": "reframe", "clip_id": "<uuid>", "preset": "talking_head"|"sports"|"pets"|"cars"}
   - Applies AI vertical reframe with subject tracking.
3. {"action": "change_captions", "clip_id": "<uuid>", "style": "default"|"bold"|"vibrant"|"tiktok"|"neon"|"podcast"|"minimal"|"cinematic"|"cyber"|"clean"}
   - Changes caption preset style.
4. {"action": "translate_captions", "clip_id": "<uuid>", "language": "en"|"ko"|"ja"|"zh"|"es"|"fr"|"de"|"pt"}
   - Translates captions to the specified language.
5. {"action": "boost_originality", "clip_id": "<uuid>", "intensity": "light"|"balanced"|"strong"}
   - Applies visual transformations for originality (brightness/contrast/saturation).
6. {"action": "merge", "clip_ids": ["<uuid>", "<uuid>", ...]}
   - Merges multiple clips into one.
7. {"action": "delete", "clip_id": "<uuid>"}
   - Deletes the clip.

You may also output an array of actions if multiple edits are needed.
If the instruction is unclear or impossible, respond with:
{"action": "error", "message": "explanation"}

Return ONLY valid JSON. No markdown, no explanations.
User instruction: "INSTRUCTION_PLACEHOLDER"
Available clip IDs: [CLIP_IDS_PLACEHOLDER]"##;

#[derive(Deserialize)]
struct AiEditRequest {
    clip_ids: Vec<Uuid>,
    instruction: String,
    gemini_api_key: Option<String>,
}

#[derive(Serialize)]
struct AiEditResponse {
    message: String,
    actions_applied: Vec<Value>,
}

async fn ai_edit_handler(
    State(state): State<AppState>,
    Path(task_id): Path<Uuid>,
    Json(req): Json<AiEditRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    execute_ai_edit(&state, &task_id, req.clip_ids, req.instruction, req.gemini_api_key).await
}

/// Shared NovaEdit implementation — used by the REST route and by the MCP
/// `run_ai_edit` tool. Plans and executes edit actions against the task's clips.
pub async fn execute_ai_edit(
    state: &AppState,
    task_id: &Uuid,
    clip_ids: Vec<Uuid>,
    instruction: String,
    api_key: Option<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let gemini_key = api_key
        .filter(|k| !k.trim().is_empty())
        .or_else(|| {
            std::env::var("GEMINI_API_KEY").ok().filter(|k| !k.trim().is_empty())
        })
        .ok_or_else(|| {
            (StatusCode::BAD_REQUEST, Json(json!({"error": "Gemini API key required"})))
        })?;

    let gemini_model = std::env::var("GEMINI_MODEL")
        .unwrap_or_else(|_| "gemini-3.1-flash-lite".into());

    let clip_ids_str = clip_ids.iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(", ");

    let system_prompt = AI_EDIT_SYSTEM_PROMPT
        .replace("INSTRUCTION_PLACEHOLDER", &instruction)
        .replace("CLIP_IDS_PLACEHOLDER", &clip_ids_str);

    // Call Gemini
    let body = json!({
        "systemInstruction": {
            "parts": [{"text": system_prompt}]
        },
        "contents": [{
            "role": "user",
            "parts": [{"text": instruction}]
        }],
        "generationConfig": {
            "temperature": 0.2,
            "maxOutputTokens": 2048,
            "responseMimeType": "application/json"
        }
    });

    let url = format!("https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent", gemini_model);

    let client = reqwest::Client::new();
    let response = client
        .post(&url).header("x-goog-api-key", &*gemini_key)
        .json(&body)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| {
            (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Gemini request failed: {}", e)})))
        })?;

    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        return Err((StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Gemini error {}: {}", status, text)}))));
    }

    let resp: Value = response.json().await.map_err(|e| {
        (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Failed to parse Gemini response: {}", e)})))
    })?;

    let content_text = resp
        .pointer("/candidates/0/content/parts/0/text")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            (StatusCode::BAD_GATEWAY, Json(json!({"error": "No text in Gemini response"})))
        })?;

    let clean = content_text
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    let parsed: Value = serde_json::from_str(clean).map_err(|e| {
        (StatusCode::BAD_GATEWAY, Json(json!({"error": format!("Failed to parse action JSON: {}", e)})))
    })?;

    // Execute actions
    let actions = match parsed {
        Value::Array(ref arr) => arr.clone(),
        Value::Object(_) => vec![parsed.clone()],
        _ => vec![],
    };

    let task = edit::get_task(&state.db, &task_id.to_string())
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, Json(json!({"error": e.to_string()}))))?;

    let mut results = Vec::new();
    for action in &actions {
        let action_type = action["action"].as_str().unwrap_or("unknown");
        if action_type == "error" {
            let msg = action["message"].as_str().unwrap_or("Unknown error");
            return Err((StatusCode::BAD_REQUEST, Json(json!({"error": msg}))));
        }
        let outcome = apply_action(state, &task, action, &gemini_key, &gemini_model).await;
        let mut result = json!({
            "action": action_type,
            "clip_id": action["clip_id"],
            "status": if outcome.is_ok() { "applied" } else { "failed" },
        });
        if let Err(e) = outcome {
            result["error"] = json!(e.to_string());
        }
        results.push(result);
    }

    Ok(Json(json!({
        "message": "AI edit actions processed",
        "actions_applied": results
    })))
}

async fn apply_action(
    state: &AppState,
    task: &novaclip_db::Task,
    action: &Value,
    gemini_key: &str,
    gemini_model: &str,
) -> anyhow::Result<()> {
    let db = &state.db;
    let kind = action["action"].as_str().unwrap_or("unknown");

    if kind == "merge" {
        let ids: Vec<String> = action["clip_ids"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str()).map(String::from).collect())
            .unwrap_or_default();
        edit::merge(db, &task.id, &ids).await?;
        return Ok(());
    }

    let clip = edit::get_clip(db, &task.id, action["clip_id"].as_str().unwrap_or("")).await?;
    match kind {
        "trim" => {
            edit::trim(
                db,
                &clip,
                action["start_offset"].as_f64().unwrap_or(0.0),
                action["end_offset"].as_f64().unwrap_or(0.0),
            )
            .await?;
        }
        "delete" => {
            sqlx::query("DELETE FROM generated_clips WHERE id = ? AND task_id = ?")
                .bind(&clip.id)
                .bind(&task.id)
                .execute(db)
                .await?;
        }
        "change_captions" => {
            let options = CaptionOptions {
                template: Some(action["style"].as_str().unwrap_or("default").to_string()),
                ..Default::default()
            };
            edit::recaption(db, task, &clip, options).await?;
        }
        "translate_captions" => {
            let language = action["language"].as_str().unwrap_or("").to_string();
            if language.is_empty() {
                anyhow::bail!("No target language given");
            }
            let options = CaptionOptions {
                translate: Some(Translation {
                    language,
                    model: gemini_model.to_string(),
                    api_key: gemini_key.to_string(),
                }),
                ..Default::default()
            };
            edit::recaption(db, task, &clip, options).await?;
        }
        "boost_originality" => {
            edit::boost(db, &clip, action["intensity"].as_str().unwrap_or("balanced")).await?;
        }
        "reframe" => {
            edit::reframe(db, task, &clip, action["preset"].as_str().unwrap_or("talking_head")).await?;
        }
        other => anyhow::bail!("Unsupported action: {}", other),
    }
    Ok(())
}
