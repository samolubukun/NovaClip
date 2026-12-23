//! Clip editing shared by the REST routes, NovaEdit chat and the MCP tools.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use novaclip_db::{DbPool, GeneratedClip, Task};
use tokio::process::Command;
use uuid::Uuid;

use crate::pipeline::caption::{burn_captions, get_caption_style};
use crate::pipeline::originality::apply_originality_boost;
use crate::pipeline::reframe::{apply_vertical_reframe, ReframeOptions};
use crate::pipeline::transcribe::DeepgramWord;
use crate::pipeline::translate::translate_words;

/// Caption overrides; anything left as `None` comes from the task's settings.
#[derive(Default)]
pub struct CaptionOptions {
    pub template: Option<String>,
    pub font_family: Option<String>,
    pub font_size: Option<i32>,
    pub font_color: Option<String>,
    pub highlight_color: Option<String>,
    /// Vertical position as a fraction of the frame height.
    pub position_y_frac: Option<f64>,
    pub uppercase: Option<bool>,
    pub word_pop: Option<bool>,
    /// Replacement caption text, spread evenly over the clip.
    pub text: Option<String>,
    pub translate: Option<Translation>,
}

pub struct Translation {
    pub language: String,
    pub model: String,
    pub api_key: String,
}

pub async fn get_task(db: &DbPool, task_id: &str) -> Result<Task> {
    sqlx::query_as::<_, Task>("SELECT * FROM tasks WHERE id = ?")
        .bind(task_id)
        .fetch_optional(db)
        .await?
        .context("Task not found")
}

pub async fn list_clips(db: &DbPool, task_id: &str) -> Result<Vec<GeneratedClip>> {
    Ok(sqlx::query_as::<_, GeneratedClip>(
        "SELECT * FROM generated_clips WHERE task_id = ? ORDER BY clip_order ASC",
    )
    .bind(task_id)
    .fetch_all(db)
    .await?)
}

pub async fn get_clip(db: &DbPool, task_id: &str, clip_id: &str) -> Result<GeneratedClip> {
    sqlx::query_as::<_, GeneratedClip>("SELECT * FROM generated_clips WHERE id = ? AND task_id = ?")
        .bind(clip_id)
        .bind(task_id)
        .fetch_optional(db)
        .await?
        .context("Clip not found")
}

fn sibling(path: &str, prefix: &str) -> PathBuf {
    let parent = Path::new(path).parent().unwrap_or(Path::new("."));
    parent.join(format!("{}_{}.mp4", prefix, Uuid::new_v4().simple()))
}

fn utf8(path: &Path) -> Result<&str> {
    path.to_str().context("Path is not valid UTF-8")
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().to_string()
}

async fn run_ffmpeg(args: &[&str]) -> Result<()> {
    let status = Command::new("ffmpeg").args(args).status().await.context("Failed to run ffmpeg")?;
    if !status.success() {
        bail!("ffmpeg failed");
    }
    Ok(())
}

pub async fn probe_size(path: &str) -> Result<(u32, u32)> {
    let out = Command::new("ffprobe")
        .args([
            "-v", "error", "-select_streams", "v:0",
            "-show_entries", "stream=width,height", "-of", "csv=p=0:s=x", path,
        ])
        .output()
        .await
        .context("Failed to run ffprobe")?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (w, h) = text.split_once('x').context("Could not read the video size")?;
    Ok((w.trim().parse()?, h.trim().parse()?))
}

/// Give every word of `text` an equal share of the clip.
fn spread_words(text: &str, duration: f64) -> Vec<DeepgramWord> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let step = duration / words.len().max(1) as f64;
    words
        .iter()
        .enumerate()
        .map(|(i, w)| DeepgramWord {
            word: w.to_string(),
            start: i as f64 * step,
            end: (i + 1) as f64 * step,
            confidence: 1.0,
            punctuated_word: Some(w.to_string()),
            speaker: None,
        })
        .collect()
}

/// Word timings relative to the start of the clip.
fn clip_words(clip: &GeneratedClip) -> Vec<DeepgramWord> {
    clip.words_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Vec<DeepgramWord>>(s).ok())
        .filter(|w| !w.is_empty())
        .unwrap_or_else(|| spread_words(clip.transcript_text.as_deref().unwrap_or(""), clip.duration))
}

/// The caption-free video that new captions can safely be burned onto.
fn clean_source(task: &Task, clip: &GeneratedClip) -> Result<String> {
    if let Some(path) = clip.clean_path.as_deref().filter(|p| Path::new(p).exists()) {
        return Ok(path.to_string());
    }
    if !task.add_subtitles && Path::new(&clip.file_path).exists() {
        return Ok(clip.file_path.clone());
    }
    bail!("This clip has captions burned in and no caption-free copy. Run the task again to restyle it.")
}

async fn save_video(db: &DbPool, clip_id: &str, file: &Path, clean: Option<&str>) -> Result<()> {
    sqlx::query(
        "UPDATE generated_clips SET file_path = ?, filename = ?, clean_path = ?, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(utf8(file)?)
    .bind(file_name(file))
    .bind(clean)
    .bind(clip_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Burn captions onto the clean copy of a clip and make that the clip's video.
pub async fn recaption(
    db: &DbPool,
    task: &Task,
    clip: &GeneratedClip,
    opts: CaptionOptions,
) -> Result<PathBuf> {
    let base = clean_source(task, clip)?;

    let mut words = match opts.text.as_deref() {
        Some(text) => spread_words(text, clip.duration),
        None => clip_words(clip),
    };
    if words.is_empty() {
        bail!("Clip has no transcript, so there is nothing to caption");
    }
    if let Some(t) = &opts.translate {
        let translated = {
            let refs: Vec<&DeepgramWord> = words.iter().collect();
            translate_words(&refs, &t.language, &t.model, &t.api_key).await?
        };
        words = translated;
    }

    let template_changed = opts.template.is_some();
    let mut style = get_caption_style(
        opts.template.as_deref().unwrap_or(&task.caption_template),
        opts.font_family.as_deref().unwrap_or(&task.font_family),
        opts.font_size.unwrap_or(task.font_size),
        opts.font_color.as_deref().unwrap_or(&task.font_color),
    );
    let highlight = match (&opts.highlight_color, template_changed) {
        (Some(c), _) => Some(c.as_str()),
        (None, false) => Some(task.highlight_color.as_str()),
        (None, true) => None,
    };
    if let Some(h) = highlight.map(|c| c.trim_start_matches('#')) {
        if h.len() == 6 && h.chars().all(|c| c.is_ascii_hexdigit()) {
            style.highlight_color = format!("&H00{}{}{}&", &h[4..6], &h[2..4], &h[0..2]);
        }
    }
    style.word_pop = opts.word_pop.unwrap_or(task.caption_animation == "word_pop");
    if let Some(y) = opts.position_y_frac {
        style.position_y_frac = y;
    }
    if let Some(u) = opts.uppercase {
        style.uppercase = u;
    }

    let (width, height) = probe_size(&base).await?;
    let output_dir = Path::new(&base).parent().unwrap_or(Path::new("."));
    let refs: Vec<&DeepgramWord> = words.iter().collect();
    let mut output = burn_captions(
        Path::new(&base), output_dir, &refs, 0.0, &style, None, clip.duration, width, height,
    )
    .await?;

    if task.originality_boost != "none" {
        let boosted = sibling(&base, "boost");
        apply_originality_boost(&output, &boosted, &task.originality_boost).await?;
        if boosted.exists() {
            tokio::fs::remove_file(&output).await.ok();
            output = boosted;
        }
    }

    save_video(db, &clip.id, &output, Some(&base)).await?;
    Ok(output)
}

async fn cut(input: &str, start: f64, duration: f64) -> Result<PathBuf> {
    let output = sibling(input, "trim");
    run_ffmpeg(&[
        "-y", "-ss", &start.to_string(), "-i", input, "-t", &duration.to_string(),
        "-c:v", "libx264", "-crf", "18", "-preset", "fast", "-c:a", "aac",
        utf8(&output)?,
    ])
    .await?;
    Ok(output)
}

/// Remove `start_offset` and `end_offset` seconds. Returns the new duration and path.
pub async fn trim(
    db: &DbPool,
    clip: &GeneratedClip,
    start_offset: f64,
    end_offset: f64,
) -> Result<(f64, PathBuf)> {
    let start = start_offset.max(0.0);
    let duration = clip.duration - start - end_offset.max(0.0);
    if duration <= 0.0 {
        bail!("Trim would produce an empty clip");
    }
    let output = cut(&clip.file_path, start, duration).await?;
    let clean = match clip.clean_path.as_deref().filter(|p| Path::new(p).exists()) {
        Some(p) => Some(cut(p, start, duration).await?),
        None => None,
    };
    let words: Vec<DeepgramWord> = clip_words(clip)
        .into_iter()
        .filter(|w| w.end > start && w.start < start + duration)
        .map(|mut w| {
            w.start = (w.start - start).max(0.0);
            w.end = (w.end - start).min(duration);
            w
        })
        .collect();
    let transcript = words.iter().map(|w| w.word.as_str()).collect::<Vec<_>>().join(" ");

    sqlx::query(
        "UPDATE generated_clips SET file_path = ?, filename = ?, duration = ?, clean_path = ?, words_json = ?, transcript_text = ?, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(utf8(&output)?)
    .bind(file_name(&output))
    .bind(duration)
    .bind(clean.as_ref().and_then(|p| p.to_str()))
    .bind(serde_json::to_string(&words)?)
    .bind(transcript)
    .bind(&clip.id)
    .execute(db)
    .await?;
    Ok((duration, output))
}

/// Split one clip into two at `at` seconds. Returns the id of the new first half.
pub async fn split(db: &DbPool, clip: &GeneratedClip, at: f64) -> Result<String> {
    if !(at > 0.0 && at < clip.duration) {
        bail!("Split time must fall inside the clip");
    }
    let new_id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO generated_clips (id, task_id, clip_order, filename, file_path, start_time, end_time, duration, \
         transcript_text, relevance_score, virality_score, hook_score, engagement_score, value_score, \
         shareability_score, hook_type, hook_title, reasoning, clean_path, words_json) \
         SELECT ?, task_id, clip_order, filename, file_path, start_time, end_time, duration, \
         transcript_text, relevance_score, virality_score, hook_score, engagement_score, value_score, \
         shareability_score, hook_type, hook_title, reasoning, clean_path, words_json \
         FROM generated_clips WHERE id = ?",
    )
    .bind(&new_id)
    .bind(&clip.id)
    .execute(db)
    .await?;
    let first = get_clip(db, &clip.task_id, &new_id).await?;
    trim(db, &first, 0.0, clip.duration - at).await?;
    trim(db, clip, at, 0.0).await?;
    Ok(new_id)
}

/// Join clips into a new clip; the originals are kept. Returns the new clip id.
pub async fn merge(db: &DbPool, task_id: &str, clip_ids: &[String]) -> Result<String> {
    if clip_ids.len() < 2 {
        bail!("Merging needs at least two clips");
    }
    let mut clips = Vec::new();
    for id in clip_ids {
        clips.push(get_clip(db, task_id, id).await?);
    }
    let (width, height) = probe_size(&clips[0].file_path).await?;

    let mut args: Vec<String> = vec!["-y".into()];
    let mut filter = String::new();
    let mut pads = String::new();
    for (i, c) in clips.iter().enumerate() {
        args.push("-i".into());
        args.push(c.file_path.clone());
        filter.push_str(&format!(
            "[{i}:v]scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30[v{i}];[{i}:a]aresample=44100[a{i}];"
        ));
        pads.push_str(&format!("[v{i}][a{i}]"));
    }
    filter.push_str(&format!("{pads}concat=n={}:v=1:a=1[v][a]", clips.len()));
    let output = sibling(&clips[0].file_path, "merged");
    args.extend(
        ["-filter_complex", &filter, "-map", "[v]", "-map", "[a]", "-c:v", "libx264",
         "-preset", "fast", "-crf", "18", "-pix_fmt", "yuv420p", "-c:a", "aac", utf8(&output)?]
            .iter()
            .map(|s| s.to_string()),
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_ffmpeg(&args).await?;

    let new_id = Uuid::new_v4().to_string();
    let duration: f64 = clips.iter().map(|c| c.duration).sum();
    let transcript = clips
        .iter()
        .filter_map(|c| c.transcript_text.as_deref())
        .collect::<Vec<_>>()
        .join(" ");
    let next_order: i32 = list_clips(db, task_id).await?.iter().map(|c| c.clip_order).max().unwrap_or(0) + 1;
    let first = &clips[0];
    sqlx::query(
        "INSERT INTO generated_clips (id, task_id, clip_order, filename, file_path, start_time, end_time, duration, \
         transcript_text, relevance_score, virality_score, hook_score, engagement_score, value_score, \
         shareability_score, hook_type, hook_title, reasoning) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
    )
    .bind(&new_id)
    .bind(task_id)
    .bind(next_order)
    .bind(file_name(&output))
    .bind(utf8(&output)?)
    .bind(&first.start_time)
    .bind(&clips[clips.len() - 1].end_time)
    .bind(duration)
    .bind(transcript)
    .bind(first.relevance_score)
    .bind(first.virality_score)
    .bind(first.hook_score)
    .bind(first.engagement_score)
    .bind(first.value_score)
    .bind(first.shareability_score)
    .bind(first.hook_type.as_deref())
    .bind(first.hook_title.as_deref())
    .bind("Merged clip")
    .execute(db)
    .await?;
    Ok(new_id)
}

/// Apply the originality filters to the clip and its clean copy.
pub async fn boost(db: &DbPool, clip: &GeneratedClip, intensity: &str) -> Result<()> {
    if !matches!(intensity, "light" | "balanced" | "strong") {
        bail!("Intensity must be light, balanced or strong");
    }
    let output = sibling(&clip.file_path, "boost");
    apply_originality_boost(Path::new(&clip.file_path), &output, intensity).await?;
    let clean = match clip.clean_path.as_deref().filter(|p| Path::new(p).exists()) {
        Some(p) => {
            let boosted = sibling(p, "boost");
            apply_originality_boost(Path::new(p), &boosted, intensity).await?;
            Some(utf8(&boosted)?.to_string())
        }
        None => None,
    };
    save_video(db, &clip.id, &output, clean.as_deref()).await
}

/// Track the subject into a 9:16 frame, keeping captions on top.
pub async fn reframe(db: &DbPool, task: &Task, clip: &GeneratedClip, preset: &str) -> Result<()> {
    let base = clean_source(task, clip)?;
    let (width, height) = probe_size(&base).await?;
    if height > width {
        bail!("This clip is already vertical");
    }
    let preset = match preset {
        "sports" | "pets" | "cars" => preset,
        _ => "talking_head",
    };
    let output = sibling(&base, "reframe");
    apply_vertical_reframe(Path::new(&base), &output, preset, 1, &ReframeOptions::default()).await?;

    if clip.clean_path.is_some() {
        let mut reframed = clip.clone();
        reframed.clean_path = Some(utf8(&output)?.to_string());
        recaption(db, task, &reframed, CaptionOptions::default()).await?;
        Ok(())
    } else {
        save_video(db, &clip.id, &output, None).await
    }
}
