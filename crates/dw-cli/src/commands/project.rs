use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

/// Project manifest parsed from dw.toml.
#[derive(Debug, Deserialize)]
pub struct ProjectManifest {
    pub project: Option<ProjectInfo>,
    #[serde(default)]
    pub steps: BTreeMap<String, StepDef>,
}

#[derive(Debug, Deserialize)]
pub struct ProjectInfo {
    pub name: Option<String>,
    pub setup: Option<String>,
    /// Full workflow instructions shown by `dw project info`.
    #[serde(default)]
    pub workflow: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct StepDef {
    pub description: Option<String>,
    pub run: String,
}

const RUN_STATE_FILE: &str = ".dw-run.json";
const PROJECT_STEP_MIN_OAUTH_TTL_SECS: i64 = 840;

/// Persistent run state written during `run-all`.
#[derive(Debug, Serialize, Deserialize)]
struct RunState {
    started_at: String,
    last_completed_step: usize,
    total_steps: usize,
    /// Hash of the workflow commands for change detection.
    #[serde(default)]
    workflow_hash: String,
    steps: Vec<StepState>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StepState {
    index: usize,
    command: String,
    status: String, // "completed", "failed", "skipped"
    #[serde(skip_serializing_if = "Option::is_none")]
    at: Option<String>,
}

impl RunState {
    fn new(total: usize, workflow_hash: String) -> Self {
        Self {
            started_at: chrono::Utc::now().to_rfc3339(),
            last_completed_step: 0,
            total_steps: total,
            workflow_hash,
            steps: Vec::new(),
        }
    }

    fn save(&self, dir: &Path) -> anyhow::Result<()> {
        let path = dir.join(RUN_STATE_FILE);
        let tmp = dir.join(".dw-run.json.tmp");
        let json = serde_json::to_string_pretty(self)?;
        // Safe atomic write: temp → rename over destination.
        // On failure, the previous state is preserved via backup.
        std::fs::write(&tmp, json)?;
        let backup = dir.join(".dw-run.json.bak");
        let had_existing = path.exists();
        if had_existing {
            let _ = std::fs::remove_file(&backup); // remove stale backup first
            std::fs::rename(&path, &backup)?;
        }
        if let Err(e) = std::fs::rename(&tmp, &path) {
            // Restore backup on failure
            if had_existing {
                let _ = std::fs::rename(&backup, &path);
            }
            return Err(e.into());
        }
        let _ = std::fs::remove_file(&backup);
        Ok(())
    }

    fn load(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join(RUN_STATE_FILE);
        let contents = std::fs::read_to_string(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                anyhow::anyhow!("No run state found. Run `dw project run-all` first.")
            }
            _ => {
                anyhow::anyhow!("Could not read {}: {}", path.display(), e)
            }
        })?;
        serde_json::from_str(&contents).map_err(|e| {
            anyhow::anyhow!(
                "Run state file is corrupt ({}). A run may be in progress. \
                 Use `dw project clean` to reset.",
                e
            )
        })
    }

    fn record_step(&mut self, index: usize, command: &str, status: &str) {
        // Update existing entry for this index, or append new
        if let Some(existing) = self.steps.iter_mut().find(|s| s.index == index) {
            existing.status = status.to_string();
            existing.at = Some(chrono::Utc::now().to_rfc3339());
        } else {
            self.steps.push(StepState {
                index,
                command: command.to_string(),
                status: status.to_string(),
                at: Some(chrono::Utc::now().to_rfc3339()),
            });
        }
        if status == "completed" {
            self.last_completed_step = index;
        }
    }
}

/// Compute a hash of the workflow step commands for change detection.
fn compute_workflow_hash(steps: &[(usize, &str)]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for (_, cmd) in steps {
        hasher.update(cmd.as_bytes());
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

/// Loaded manifest with its directory (for setting cwd).
struct LoadedManifest {
    manifest: ProjectManifest,
    dir: PathBuf,
}

/// Load dw.toml and return the manifest + its parent directory.
fn load_manifest() -> anyhow::Result<LoadedManifest> {
    let path = find_manifest()?;
    let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let contents = std::fs::read_to_string(&path)
        .map_err(|e| anyhow::anyhow!("Could not read {}: {}", path.display(), e))?;
    let manifest: ProjectManifest =
        toml::from_str(&contents).map_err(|e| anyhow::anyhow!("Invalid dw.toml: {}", e))?;
    Ok(LoadedManifest { manifest, dir })
}

/// Search for dw.toml in the current directory and parents.
fn find_manifest() -> anyhow::Result<PathBuf> {
    let mut dir = std::env::current_dir()?;
    loop {
        let candidate = dir.join("dw.toml");
        if candidate.is_file() {
            return Ok(candidate);
        }
        if !dir.pop() {
            anyhow::bail!(
                "No dw.toml found in this directory or any parent. \
                 Create a dw.toml or run from a project directory."
            );
        }
    }
}

/// Run the project setup command.
pub fn setup() -> anyhow::Result<()> {
    let loaded = load_manifest()?;
    let setup_cmd = loaded
        .manifest
        .project
        .as_ref()
        .and_then(|p| p.setup.as_deref())
        .unwrap_or("uv sync");

    eprintln!("Running setup: {}", setup_cmd);
    run_shell_command(setup_cmd, &[], &loaded.dir, None)
}

/// Run a named step from dw.toml. The `account_override` is passed from the
/// `--account` global flag so the subprocess gets the correct API key.
pub async fn run(
    step: &str,
    extra_args: &[String],
    account_override: Option<&str>,
    api_key_override: Option<&str>,
) -> anyhow::Result<()> {
    let loaded = load_manifest()?;
    let step_def = loaded.manifest.steps.get(step).ok_or_else(|| {
        let available: Vec<_> = loaded.manifest.steps.keys().map(|k| k.as_str()).collect();
        anyhow::anyhow!(
            "Step '{}' not found in dw.toml. Available steps: {}",
            step,
            if available.is_empty() {
                "(none)".to_string()
            } else {
                available.join(", ")
            }
        )
    })?;

    if let Some(ref desc) = step_def.description {
        eprintln!("{}", desc);
    }

    let api_key = resolve_inference_key(account_override, api_key_override).await?;
    run_shell_command(&step_def.run, extra_args, &loaded.dir, api_key.as_deref())
}

/// Show project info and available steps.
pub fn info() -> anyhow::Result<()> {
    let loaded = load_manifest()?;

    if let Some(ref project) = loaded.manifest.project
        && let Some(ref name) = project.name
    {
        println!("Project: {}", name);
    }
    let setup_cmd = loaded
        .manifest
        .project
        .as_ref()
        .and_then(|p| p.setup.as_deref())
        .unwrap_or("uv sync");
    println!("Setup:   {}", setup_cmd);
    println!();

    if !loaded.manifest.steps.is_empty() {
        // Display steps in workflow order (fall back to alphabetical for unlisted steps)
        let workflow_order: Vec<&str> = loaded
            .manifest
            .project
            .as_ref()
            .and_then(|p| p.workflow.as_ref())
            .map(|w| {
                w.iter()
                    .filter_map(|line| {
                        // Extract step name from "dw project run <step> ..."
                        let parts: Vec<&str> = line.split_whitespace().collect();
                        if parts.len() >= 4
                            && parts[0] == "dw"
                            && parts[1] == "project"
                            && parts[2] == "run"
                        {
                            Some(parts[3])
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        // Precompute position map for O(1) lookup during sort
        let pos_map: std::collections::HashMap<&str, usize> = workflow_order
            .iter()
            .enumerate()
            .map(|(i, name)| (*name, i))
            .collect();

        let mut ordered_steps: Vec<(&String, &StepDef)> = loaded.manifest.steps.iter().collect();
        ordered_steps.sort_by(|(a, _), (b, _)| {
            let pos_a = pos_map.get(a.as_str()).copied().unwrap_or(usize::MAX);
            let pos_b = pos_map.get(b.as_str()).copied().unwrap_or(usize::MAX);
            pos_a.cmp(&pos_b).then_with(|| a.cmp(b))
        });

        println!("Custom Project Steps (run with `dw project run <step>`):");
        for (name, step) in &ordered_steps {
            let desc = step.description.as_deref().unwrap_or(&step.run);
            println!("  {:<20} {}", name, desc);
        }
        println!();
    }

    // Show workflow if defined and non-empty
    if let Some(ref project) = loaded.manifest.project
        && let Some(ref workflow) = project.workflow
        && !workflow.is_empty()
    {
        println!("Workflow:");
        for (i, step) in workflow.iter().enumerate() {
            println!("  {}. {}", i + 1, step);
        }
        eprintln!("Note: `dw project run-all` skips setup. Step numbers in --from exclude setup.");
        println!();
    }

    Ok(())
}

/// Initialize a new project with scaffolding.
pub fn init(
    name: Option<&str>,
    template: Option<&str>,
    with_sdks: &[String],
) -> anyhow::Result<()> {
    use std::io::{IsTerminal, Write};

    let interactive = std::io::stdin().is_terminal();

    // Interactive name prompt if not provided
    let project_name = if let Some(n) = name {
        n.to_string()
    } else if !interactive {
        anyhow::bail!(
            "Project name is required in non-interactive mode. Usage: dw project init <name>"
        );
    } else {
        eprint!("Project name: ");
        std::io::stderr().flush()?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        let trimmed = input.trim().to_string();
        if trimmed.is_empty() {
            anyhow::bail!("Project name is required.");
        }
        trimmed
    };

    // Interactive template selection if not provided
    let template_name = if let Some(t) = template {
        t.to_string()
    } else if !interactive {
        "single-batch".to_string()
    } else {
        eprintln!("\nTemplate:");
        eprintln!("  1. single-batch  — prepare → submit → analyze (default)");
        eprintln!("  2. pipeline      — multi-stage with transform between batches");
        eprintln!("  3. shell         — bash scripts, no Python");
        eprintln!("  4. minimal       — just dw.toml and directories");
        eprint!("\nChoice [1]: ");
        std::io::stderr().flush()?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        match input.trim() {
            "" | "1" | "single-batch" => "single-batch".to_string(),
            "2" | "pipeline" => "pipeline".to_string(),
            "3" | "shell" => "shell".to_string(),
            "4" | "minimal" => "minimal".to_string(),
            other => {
                eprintln!("Unknown template '{}', using single-batch.", other);
                "single-batch".to_string()
            }
        }
    };

    // Interactive SDK selection if no --with flags and using Python templates
    // Only prompt for SDKs in fully interactive mode (no flags provided at all)
    let effective_sdks: Vec<String> = if with_sdks.is_empty()
        && interactive
        && name.is_none()
        && template.is_none()
        && matches!(template_name.as_str(), "single-batch" | "pipeline")
    {
        eprintln!("\nOptional SDKs (enter numbers, comma-separated, or press Enter to skip):");
        eprintln!("  1. autobatcher  — automatic batching behind an async OpenAI client");
        eprintln!("  2. parfold      — LLM-powered data primitives (sort, filter, map)");
        eprint!("\nInclude [none]: ");
        std::io::stderr().flush()?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        let mut sdks = Vec::new();
        for part in input.trim().split(',') {
            match part.trim() {
                "1" | "autobatcher" => sdks.push("autobatcher".to_string()),
                "2" | "parfold" => sdks.push("parfold".to_string()),
                "" => {}
                _ => {}
            }
        }
        sdks
    } else {
        with_sdks.to_vec()
    };

    // Validate name: alphanumeric, hyphens, underscores only.
    // Dots are excluded because they break TOML bare keys and Python package names.
    if project_name.is_empty()
        || !project_name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    {
        anyhow::bail!(
            "Invalid project name '{}'. Use only letters, numbers, hyphens, and underscores.",
            project_name
        );
    }

    // Validate template before any filesystem writes
    if template.is_some()
        && !matches!(
            template_name.as_str(),
            "single-batch" | "pipeline" | "shell" | "minimal"
        )
    {
        anyhow::bail!(
            "Unknown template '{}'. Options: single-batch, pipeline, shell, minimal",
            template_name
        );
    }

    let dir = Path::new(&project_name);
    if dir.exists() {
        anyhow::bail!("Directory '{}' already exists.", project_name);
    }

    // Create directories
    std::fs::create_dir_all(dir.join("batches"))?;
    std::fs::create_dir_all(dir.join("results"))?;

    // Generate files based on template
    match template_name.as_str() {
        "single-batch" => {
            generate_single_batch(dir, &project_name, &effective_sdks)?;
        }
        "pipeline" => {
            generate_pipeline(dir, &project_name, &effective_sdks)?;
        }
        "shell" => {
            generate_shell(dir, &project_name)?;
        }
        "minimal" => {
            generate_minimal(dir, &project_name)?;
        }
        _ => {
            // Validated above — this is the interactive fallback
            generate_single_batch(dir, &project_name, &effective_sdks)?;
        }
    }

    eprintln!("\nCreated {}/", project_name);
    eprintln!("  dw.toml          Project manifest");
    match template_name.as_str() {
        "shell" => {
            eprintln!("  scripts/         Shell scripts");
        }
        "minimal" => {}
        _ => {
            eprintln!("  pyproject.toml   Python dependencies");
            eprintln!("  src/             Project source code");
        }
    }
    eprintln!("  batches/         Batch JSONL files");
    eprintln!("  results/         Results and analysis");
    eprintln!("\nGet started:");
    eprintln!("  cd {}", project_name);
    eprintln!("  dw project info");

    Ok(())
}

/// Run all workflow steps sequentially (skipping setup), with state tracking.
///
/// For OAuth accounts, `DOUBLEWORD_API_KEY` injected into a child step is a
/// 15-minute access token, refreshed before each step. A single child step
/// that runs longer than 15 minutes should invoke `dw auth token` dynamically
/// instead of continuing to reuse its original environment variable.
pub async fn run_all(
    from: usize,
    continue_run: bool,
    account_override: Option<&str>,
    api_key_override: Option<&str>,
) -> anyhow::Result<()> {
    let loaded = load_manifest()?;
    let workflow = loaded
        .manifest
        .project
        .as_ref()
        .and_then(|p| p.workflow.as_ref())
        .ok_or_else(|| anyhow::anyhow!("No workflow defined in dw.toml."))?;

    if workflow.is_empty() {
        anyhow::bail!("Workflow is empty in dw.toml.");
    }

    // Filter out setup steps, comments, and blank lines; reindex contiguously (1-based)
    let steps: Vec<(usize, &str)> = workflow
        .iter()
        .map(|s| s.trim())
        .filter(|s| {
            !s.is_empty()
                && !s.starts_with('#')
                && *s != "dw project setup"
                && !s.starts_with("dw project setup ")
        })
        .enumerate()
        .map(|(i, s)| (i + 1, s))
        .collect();

    let current_hash = compute_workflow_hash(&steps);

    // Check for workflow changes before computing start point
    let workflow_changed = if continue_run {
        if let Ok(prev) = RunState::load(&loaded.dir) {
            prev.workflow_hash != current_hash
        } else {
            false
        }
    } else {
        false
    };

    if workflow_changed {
        eprintln!("Warning: workflow has changed since last run. Starting fresh run.");
    }

    // Determine start point
    let start_from = if continue_run && !workflow_changed {
        let prev_state = RunState::load(&loaded.dir)?;
        let resume = prev_state.last_completed_step + 1;
        if resume > steps.len() {
            eprintln!(
                "All steps already completed. Use `dw project run-all` to start a fresh run."
            );
            return Ok(());
        }
        eprintln!(
            "Resuming from step {} (last completed: step {} of {})",
            resume, prev_state.last_completed_step, prev_state.total_steps
        );
        resume
    } else if from > 0 {
        from
    } else {
        anyhow::bail!("--from is 1-indexed. Use --from 1 to start from the beginning.");
    };

    if start_from > steps.len() {
        anyhow::bail!(
            "Step {} is out of range (workflow has {} executable steps).",
            start_from,
            steps.len()
        );
    }

    // Initialize or load state
    let mut state = if continue_run && !workflow_changed {
        RunState::load(&loaded.dir)?
    } else {
        RunState::new(steps.len(), current_hash)
    };

    let total = steps.len();

    // Record skipped steps so --continue resumes correctly
    if !continue_run {
        for (step_num, step) in &steps {
            if *step_num >= start_from {
                break;
            }
            state.record_step(*step_num, step, "skipped");
        }
        if start_from > 1 {
            state.last_completed_step = start_from - 1;
            state.save(&loaded.dir)?;
        }
    }

    for (step_num, step) in &steps {
        if *step_num < start_from {
            continue;
        }

        let api_key = resolve_inference_key(account_override, api_key_override).await?;
        eprintln!("\n[{}/{}] {}", step_num, total, step);

        match run_shell_command(step, &[], &loaded.dir, api_key.as_deref()) {
            Ok(()) => {
                state.record_step(*step_num, step, "completed");
                state.save(&loaded.dir)?;
            }
            Err(e) => {
                state.record_step(*step_num, step, "failed");
                state.save(&loaded.dir)?;
                eprintln!(
                    "\nStep {} failed. Resume with: dw project run-all --continue",
                    step_num
                );
                return Err(e);
            }
        }
    }

    eprintln!("\nAll steps completed.");
    Ok(())
}

/// Show current run status.
pub fn status() -> anyhow::Result<()> {
    let loaded = load_manifest()?;
    let state = RunState::load(&loaded.dir)?;

    println!("Run started: {}", state.started_at);
    if state.last_completed_step >= state.total_steps {
        println!(
            "Progress:    all {}/{} steps completed",
            state.total_steps, state.total_steps
        );
    } else {
        println!(
            "Progress:    step {}/{} next",
            state.last_completed_step + 1,
            state.total_steps
        );
    }
    println!();

    if state.steps.is_empty() {
        println!("No steps recorded yet.");
    } else {
        for step in &state.steps {
            let status_icon = match step.status.as_str() {
                "completed" => "✓",
                "failed" => "✗",
                "skipped" => "–",
                _ => "?",
            };
            println!("  {} [{}] {}", status_icon, step.index, step.command);
        }
    }

    // Show resume hint if the last step failed or run is incomplete
    if state.steps.last().is_some_and(|s| s.status == "failed")
        || state.last_completed_step < state.total_steps
    {
        eprintln!("\nResume with: dw project run-all --continue");
    }

    Ok(())
}

/// Clean project artifacts.
pub fn clean() -> anyhow::Result<()> {
    let loaded = load_manifest()?;
    let dir = &loaded.dir;

    let mut removed = Vec::new();

    for subdir in &["batches", "results", "output"] {
        let path = dir.join(subdir);
        if path.exists() {
            std::fs::remove_dir_all(&path)?;
            std::fs::create_dir_all(&path)?; // recreate empty
            removed.push(*subdir);
        }
    }

    // Clean run state and workflow artifacts from project root
    for file in &[
        RUN_STATE_FILE,
        ".dw-run.json.tmp",
        ".batch-id",
        "results.jsonl",
    ] {
        let path = dir.join(file);
        if path.exists() {
            std::fs::remove_file(&path)?;
            removed.push(file);
        }
    }

    if removed.is_empty() {
        eprintln!("Nothing to clean.");
    } else {
        eprintln!("Cleaned: {}", removed.join(", "));
    }

    Ok(())
}

// ===== Template generators =====

fn write_file(path: &Path, content: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, content)?;
    Ok(())
}

fn generate_minimal(dir: &Path, name: &str) -> anyhow::Result<()> {
    write_file(
        &dir.join("dw.toml"),
        &format!(
            r#"[project]
name = "{name}"
"#
        ),
    )
}

fn generate_shell(dir: &Path, name: &str) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir.join("scripts"))?;

    write_file(
        &dir.join("dw.toml"),
        &format!(
            r#"[project]
name = "{name}"
setup = "echo 'No setup needed for shell projects'"
workflow = [
    "dw project run prepare",
    "dw files stats batches/batch.jsonl",
    "dw files prepare batches/batch.jsonl --model Qwen/Qwen3-VL-30B-A3B-Instruct-FP8",
    "dw batches run batches/batch.jsonl --watch --output-id .batch-id",
    "dw batches results --from-file .batch-id -o results.jsonl",
    "dw project run analyze",
    "dw batches analytics --from-file .batch-id",
]

[steps.prepare]
description = "Generate batch JSONL"
run = "bash scripts/prepare.sh"

[steps.analyze]
description = "Analyze results"
run = "bash scripts/analyze.sh"
"#
        ),
    )?;

    write_file(
        &dir.join("scripts/prepare.sh"),
        r#"#!/bin/bash
# Generate batch-ready JSONL. Edit this to load your data and build prompts.
set -e

mkdir -p batches

cat > batches/batch.jsonl << 'JSONL'
{"custom_id":"hello-0","method":"POST","url":"/v1/chat/completions","body":{"model":"Qwen/Qwen3-VL-30B-A3B-Instruct-FP8","messages":[{"role":"user","content":"What is the capital of France?"}]}}
{"custom_id":"hello-1","method":"POST","url":"/v1/chat/completions","body":{"model":"Qwen/Qwen3-VL-30B-A3B-Instruct-FP8","messages":[{"role":"user","content":"What is the capital of Japan?"}]}}
{"custom_id":"hello-2","method":"POST","url":"/v1/chat/completions","body":{"model":"Qwen/Qwen3-VL-30B-A3B-Instruct-FP8","messages":[{"role":"user","content":"What is the capital of Brazil?"}]}}
{"custom_id":"hello-3","method":"POST","url":"/v1/chat/completions","body":{"model":"Qwen/Qwen3-VL-30B-A3B-Instruct-FP8","messages":[{"role":"user","content":"What is the capital of Australia?"}]}}
{"custom_id":"hello-4","method":"POST","url":"/v1/chat/completions","body":{"model":"Qwen/Qwen3-VL-30B-A3B-Instruct-FP8","messages":[{"role":"user","content":"What is the capital of Egypt?"}]}}
JSONL

echo "Created batches/batch.jsonl (5 requests)"
"#,
    )?;

    write_file(
        &dir.join("scripts/analyze.sh"),
        r#"#!/bin/bash
# Analyze batch results. Edit this to process your outputs.
set -e

if [ ! -f results.jsonl ]; then
    echo "Error: results.jsonl not found. Run the batch first."
    exit 1
fi

echo "Results:"
wc -l results.jsonl
echo ""
echo "First result:"
head -1 results.jsonl | python3 -m json.tool 2>/dev/null || head -1 results.jsonl
"#,
    )?;

    // Make scripts executable
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            dir.join("scripts/prepare.sh"),
            std::fs::Permissions::from_mode(0o755),
        )?;
        std::fs::set_permissions(
            dir.join("scripts/analyze.sh"),
            std::fs::Permissions::from_mode(0o755),
        )?;
    }

    Ok(())
}

fn generate_single_batch(dir: &Path, name: &str, with_sdks: &[String]) -> anyhow::Result<()> {
    write_file(
        &dir.join("dw.toml"),
        &format!(
            r#"[project]
name = "{name}"
setup = "uv sync"
workflow = [
    "dw project setup",
    "dw project run prepare",
    "dw files stats batches/batch.jsonl",
    "dw files prepare batches/batch.jsonl --model Qwen/Qwen3-VL-30B-A3B-Instruct-FP8",
    "dw batches run batches/batch.jsonl --watch --output-id .batch-id",
    "dw batches results --from-file .batch-id -o results.jsonl",
    "dw project run analyze -- -r results.jsonl",
    "dw batches analytics --from-file .batch-id",
]

[steps.prepare]
description = "Generate batch JSONL from your data"
run = "uv run {name} prepare"

[steps.analyze]
description = "Analyze batch results"
run = "uv run {name} analyze"
"#
        ),
    )?;

    generate_pyproject(dir, name, with_sdks)?;
    generate_single_batch_cli(dir, with_sdks)?;

    Ok(())
}

fn generate_pipeline(dir: &Path, name: &str, with_sdks: &[String]) -> anyhow::Result<()> {
    write_file(
        &dir.join("dw.toml"),
        &format!(
            r#"[project]
name = "{name}"
setup = "uv sync"
workflow = [
    "dw project setup",
    "dw project run prepare-stage1",
    "dw files stats batches/stage1.jsonl",
    "dw files prepare batches/stage1.jsonl --model Qwen/Qwen3-VL-30B-A3B-Instruct-FP8",
    "dw batches run batches/stage1.jsonl --watch --output-id .batch-id",
    "dw batches results --from-file .batch-id -o results/stage1.jsonl",
    "dw project run transform -- --input results/stage1.jsonl",
    "dw files prepare batches/stage2.jsonl --model Qwen/Qwen3-VL-30B-A3B-Instruct-FP8",
    "dw batches run batches/stage2.jsonl --watch --output-id .batch-id",
    "dw batches results --from-file .batch-id -o results/stage2.jsonl",
    "dw project run analyze -- -r results/stage2.jsonl",
    "dw batches analytics --from-file .batch-id",
]

[steps.prepare-stage1]
description = "Generate batch JSONL for stage 1"
run = "uv run {name} prepare-stage1"

[steps.transform]
description = "Transform stage 1 results into stage 2 inputs"
run = "uv run {name} transform"

[steps.analyze]
description = "Analyze final results"
run = "uv run {name} analyze"
"#
        ),
    )?;

    generate_pyproject(dir, name, with_sdks)?;
    generate_pipeline_cli(dir, with_sdks)?;

    Ok(())
}

fn generate_pyproject(dir: &Path, name: &str, with_sdks: &[String]) -> anyhow::Result<()> {
    let mut deps = vec!["    \"click>=8.0\"".to_string()];
    for sdk in with_sdks {
        match sdk.as_str() {
            "autobatcher" => deps.push("    \"autobatcher>=0.1\"".to_string()),
            "parfold" => deps.push("    \"parfold>=0.1\"".to_string()),
            other => eprintln!("Warning: unknown SDK '{}', skipping.", other),
        }
    }

    write_file(
        &dir.join("pyproject.toml"),
        &format!(
            r#"[build-system]
requires = ["setuptools>=64"]
build-backend = "setuptools.build_meta"

[project]
name = "{name}"
version = "0.1.0"
requires-python = ">=3.10"
dependencies = [
{deps}
]

[project.scripts]
{name} = "src.cli:main"

[tool.setuptools.packages.find]
where = ["."]
"#,
            deps = deps.join(",\n")
        ),
    )
}

fn sdk_stubs(with_sdks: &[String]) -> String {
    let mut stubs = String::new();
    for sdk in with_sdks {
        match sdk.as_str() {
            "autobatcher" => {
                stubs.push_str(
                    r#"

# ---------------------------------------------------------------------------
# Autobatcher — drop-in async OpenAI client that batches automatically
# ---------------------------------------------------------------------------
# Uncomment and adapt the function below to get started.
#
# import asyncio
# from autobatcher import AutoBatcher
#
# async def run_with_autobatcher():
#     """Process prompts via autobatcher — requests are grouped into
#     batches transparently behind an async OpenAI-compatible client."""
#     async with AutoBatcher() as client:
#         tasks = [
#             client.chat.completions.create(
#                 model="Qwen/Qwen3-VL-30B-A3B-Instruct-FP8",
#                 messages=[{"role": "user", "content": prompt}],
#             )
#             for prompt in ["Hello", "World"]
#         ]
#         results = await asyncio.gather(*tasks)
#         for r in results:
#             print(r.choices[0].message.content)
#
# # asyncio.run(run_with_autobatcher())
"#,
                );
            }
            "parfold" => {
                stubs.push_str(
                    r#"

# ---------------------------------------------------------------------------
# Parfold — LLM-powered data primitives (sort, filter, map, reduce)
# ---------------------------------------------------------------------------
# Uncomment and adapt the function below to get started.
#
# from parfold import parfold
#
# def run_with_parfold():
#     """Use parfold to apply LLM operations over a list of items."""
#     items = [
#         "The Rust programming language focuses on safety and performance.",
#         "Python is popular for data science and machine learning.",
#         "Go is designed for concurrent networked services.",
#     ]
#
#     # Filter items matching a condition (returns matching items)
#     systems = parfold.filter(items, "relates to systems programming")
#
#     # Sort items by a criterion
#     ranked = parfold.sort(items, "most relevant to backend development")
#
#     # Map: transform each item
#     summaries = parfold.map(items, "one-sentence summary")
#
#     print(summaries)
#
# # run_with_parfold()
"#,
                );
            }
            _ => {}
        }
    }
    stubs
}

fn generate_single_batch_cli(dir: &Path, with_sdks: &[String]) -> anyhow::Result<()> {
    write_file(&dir.join("src/__init__.py"), "")?;

    let stubs = sdk_stubs(with_sdks);
    let mut cli_content = String::from(
        r#""""Batch inference project. Edit prepare() and analyze() for your use case."""

import json
from pathlib import Path

import click


@click.group()
def cli():
    """Batch inference project."""
    pass


@cli.command()
@click.option("--output", "-o", default="batches/batch.jsonl", help="Output JSONL file")
def prepare(output):
    """Generate batch-ready JSONL. Edit this for your data and prompts."""
    output_path = Path(output)
    output_path.parent.mkdir(parents=True, exist_ok=True)

    # TODO: Replace with your data loading and prompt building
    prompts = [
        "What is the capital of France?",
        "Explain quantum computing in one sentence.",
        "Write a haiku about batch inference.",
        "What is the largest ocean on Earth?",
        "Name three programming languages created in the 1990s.",
        "What causes rain?",
        "Summarize the plot of Romeo and Juliet in two sentences.",
        "What is the speed of light in km/s?",
        "Explain what an API is to a five-year-old.",
        "What year did the first iPhone launch?",
    ]

    with open(output_path, "w") as f:
        for i, prompt in enumerate(prompts):
            line = {
                "custom_id": f"request-{i:04d}",
                "method": "POST",
                "url": "/v1/chat/completions",
                "body": {
                    "model": "Qwen/Qwen3-VL-30B-A3B-Instruct-FP8",
                    "messages": [{"role": "user", "content": prompt}],
                    "max_tokens": 256,
                },
            }
            f.write(json.dumps(line) + "\n")

    click.echo(f"Created {output_path} ({len(prompts)} requests)")


@cli.command()
@click.option("--results", "-r", required=True, help="Results JSONL file")
def analyze(results):
    """Analyze batch results. Edit this for your analysis logic."""
    results_path = Path(results)
    if not results_path.exists():
        raise click.ClickException(f"Results file not found: {results_path}")

    count = 0
    errors = 0
    with open(results_path) as f:
        for line in f:
            if not line.strip():
                continue
            obj = json.loads(line)
            # Handle both response formats (Doubleword and OpenAI)
            rb = obj.get("response_body") or obj.get("response", {}).get("body", {})
            choices = rb.get("choices", [])
            if choices:
                content = choices[0].get("message", {}).get("content", "")
                click.echo(f"[{obj['custom_id']}] {content[:100]}...")
                count += 1
            elif obj.get("error"):
                errors += 1

    click.echo(f"\n{count} results, {errors} errors")
"#,
    );
    cli_content.push_str(&stubs);
    cli_content.push_str(
        r#"
def main():
    cli()
"#,
    );
    write_file(&dir.join("src/cli.py"), &cli_content)
}

fn generate_pipeline_cli(dir: &Path, with_sdks: &[String]) -> anyhow::Result<()> {
    write_file(&dir.join("src/__init__.py"), "")?;

    let stubs = sdk_stubs(with_sdks);
    let mut cli_content = String::from(
        r#""""Multi-stage batch pipeline. Edit the stages for your use case."""

import json
from pathlib import Path

import click


@click.group()
def cli():
    """Multi-stage batch inference pipeline."""
    pass


@cli.command("prepare-stage1")
@click.option("--output", "-o", default="batches/stage1.jsonl", help="Output JSONL file")
def prepare_stage1(output):
    """Generate batch JSONL for stage 1. Edit this for your data."""
    output_path = Path(output)
    output_path.parent.mkdir(parents=True, exist_ok=True)

    # TODO: Replace with your data loading
    items = [
        "The history of artificial intelligence",
        "Climate change and its effects on agriculture",
        "The evolution of programming languages",
        "Space exploration milestones",
        "The future of renewable energy",
    ]

    with open(output_path, "w") as f:
        for i, item in enumerate(items):
            line = {
                "custom_id": f"stage1-{i:04d}",
                "method": "POST",
                "url": "/v1/chat/completions",
                "body": {
                    "model": "Qwen/Qwen3-VL-30B-A3B-Instruct-FP8",
                    "messages": [
                        {"role": "user", "content": f"Write a brief summary about: {item}"}
                    ],
                    "max_tokens": 512,
                },
            }
            f.write(json.dumps(line) + "\n")

    click.echo(f"Created {output_path} ({len(items)} requests)")


@cli.command()
@click.option("--input", "-i", "input_path", required=True, help="Stage 1 results JSONL")
@click.option("--output", "-o", default="batches/stage2.jsonl", help="Output JSONL file")
def transform(input_path, output):
    """Transform stage 1 results into stage 2 inputs.

    This is where you read the previous stage's outputs and build
    new prompts for the next stage. Edit for your pipeline logic.
    """
    input_file = Path(input_path)
    output_path = Path(output)
    output_path.parent.mkdir(parents=True, exist_ok=True)

    results = []
    with open(input_file) as f:
        for line in f:
            if line.strip():
                results.append(json.loads(line))

    click.echo(f"Loaded {len(results)} stage 1 results")

    # TODO: Replace with your transformation logic
    with open(output_path, "w") as f:
        for i, result in enumerate(results):
            # Extract the summary from stage 1
            rb = result.get("response_body") or result.get("response", {}).get("body", {})
            choices = rb.get("choices", [])
            summary = choices[0]["message"]["content"] if choices else ""

            # Build stage 2 prompt using stage 1 output
            line = {
                "custom_id": f"stage2-{i:04d}",
                "method": "POST",
                "url": "/v1/chat/completions",
                "body": {
                    "model": "Qwen/Qwen3-VL-30B-A3B-Instruct-FP8",
                    "messages": [
                        {
                            "role": "user",
                            "content": f"Given this summary:\n\n{summary}\n\n"
                            "List the 3 most important facts mentioned.",
                        }
                    ],
                    "max_tokens": 256,
                },
            }
            f.write(json.dumps(line) + "\n")

    click.echo(f"Created {output_path} ({len(results)} requests)")


@cli.command()
@click.option("--results", "-r", required=True, help="Final results JSONL file")
def analyze(results):
    """Analyze final pipeline results."""
    results_path = Path(results)
    if not results_path.exists():
        raise click.ClickException(f"Results file not found: {results_path}")

    count = 0
    with open(results_path) as f:
        for line in f:
            if not line.strip():
                continue
            obj = json.loads(line)
            rb = obj.get("response_body") or obj.get("response", {}).get("body", {})
            choices = rb.get("choices", [])
            if choices:
                content = choices[0].get("message", {}).get("content", "")
                click.echo(f"[{obj['custom_id']}] {content[:120]}...")
                count += 1

    click.echo(f"\n{count} final results")
"#,
    );
    cli_content.push_str(&stubs);
    cli_content.push_str(
        r#"
def main():
    cli()
"#,
    );
    write_file(&dir.join("src/cli.py"), &cli_content)
}

/// Shell-escape a single argument (POSIX).
fn shell_escape_posix(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    if arg
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '/' || c == ':')
    {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// Resolve the inference API key for the given account (or the active account
/// if `account_override` is `None`). This is the same account the user selected
/// via `dw --account <name>` or their active account from `dw account switch`.
///
/// Errors if an explicit `--account` override doesn't resolve (typo, missing).
/// Returns `Ok(None)` when no active account is set and no override was given.
async fn resolve_inference_key(
    account_override: Option<&str>,
    api_key_override: Option<&str>,
) -> anyhow::Result<Option<String>> {
    if let Some(api_key) = api_key_override.filter(|key| !key.is_empty()) {
        return Ok(Some(api_key.to_string()));
    }

    let config = crate::config::load_config();
    let credentials = crate::config::load_credentials();
    match crate::config::resolve_account(account_override, &config, &credentials) {
        Ok((account_key, account)) => {
            if account.auth_mode.as_deref() == Some("oauth") {
                let account_key = account_key.to_string();
                let token = crate::commands::auth::ensure_valid_oauth_token(
                    &account_key,
                    PROJECT_STEP_MIN_OAUTH_TTL_SECS,
                )
                .await?;
                Ok(Some(token))
            } else {
                Ok(account
                    .inference_key
                    .clone()
                    .filter(|key| !key.is_empty())
                    .or_else(|| (!account.api_key.is_empty()).then(|| account.api_key.clone())))
            }
        }
        Err(e) if account_override.is_some() => {
            anyhow::bail!("{}", e)
        }
        Err(_) => Ok(None),
    }
}

/// Execute a shell command in the manifest's directory via POSIX `sh`.
/// On Windows, requires `sh` on PATH (e.g. Git Bash, WSL, or MSYS2).
///
/// When `api_key` is `Some`, sets `DOUBLEWORD_API_KEY` in the subprocess
/// environment, always overriding any inherited value so billing matches
/// the CLI's active account (respecting `--account` overrides). When
/// `None`, the variable is explicitly removed from the subprocess to
/// prevent stale keys from leaking through.
fn run_shell_command(
    cmd: &str,
    extra_args: &[String],
    cwd: &Path,
    api_key: Option<&str>,
) -> anyhow::Result<()> {
    let full_cmd = if extra_args.is_empty() {
        cmd.to_string()
    } else {
        let escaped: Vec<String> = extra_args.iter().map(|a| shell_escape_posix(a)).collect();
        format!("{} {}", cmd, escaped.join(" "))
    };

    let mut command = Command::new("sh");
    command.args(["-c", &full_cmd]).current_dir(cwd);

    if let Some(key) = api_key {
        command.env("DOUBLEWORD_API_KEY", key);
    } else {
        command.env_remove("DOUBLEWORD_API_KEY");
    }

    let status = command.status().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "'sh' not found. On Windows, install Git Bash, WSL, or MSYS2. \
                 On other systems, ensure /bin/sh is available."
            )
        } else {
            anyhow::anyhow!("Failed to execute command: {}", e)
        }
    })?;

    if !status.success() {
        anyhow::bail!(
            "Command failed with exit code {}",
            status.code().unwrap_or(-1)
        );
    }

    Ok(())
}
