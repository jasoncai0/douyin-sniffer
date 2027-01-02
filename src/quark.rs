use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuarkUploadResult {
    pub file_names: Vec<String>,
    pub fids: Vec<String>,
    pub total_size: u64,
    pub full_path: String,
    pub instant_upload: bool,
    pub notice_text: Option<String>,
}

/// Locate the local Quark Drive CLI entrypoint (`quark-drive.cjs`).
pub fn detect_quark_cli(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if p.exists() {
            return Ok(p.to_path_buf());
        }
        bail!("specified Quark CLI path does not exist: {}", p.display());
    }

    if let Ok(env_path) = std::env::var("QUARK_DRIVE_CLI") {
        let p = PathBuf::from(&env_path);
        if p.exists() {
            return Ok(p);
        }
    }

    if let Ok(home) = std::env::var("HOME") {
        let home_dir = PathBuf::from(home);
        let candidates = [
            home_dir.join(".gemini/config/skills/quarkclouddrive/scripts/quark-drive.cjs"),
            home_dir.join(".agents/skills/quarkclouddrive/scripts/quark-drive.cjs"),
            home_dir.join(".claude/skills/quarkclouddrive/scripts/quark-drive.cjs"),
        ];
        for c in candidates {
            if c.exists() {
                return Ok(c);
            }
        }
    }

    bail!(
        "could not locate quark-drive.cjs; install quarkclouddrive skill or pass --quark-cli / set QUARK_DRIVE_CLI"
    )
}

/// Parse the final `type == "result"` NDJSON line emitted by Quark Drive CLI `upload`.
pub fn parse_upload_ndjson(stdout: &str) -> Result<QuarkUploadResult> {
    let mut final_result: Option<serde_json::Value> = None;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if v["type"].as_str() == Some("result") {
                final_result = Some(v);
            }
        }
    }

    let res = final_result.context("Quark Drive CLI did not emit a result JSON line")?;
    let code = res["code"].as_i64().unwrap_or(-1);
    let notice_text = res["notice"]["text"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if code != 0 {
        let msg = res["msg"].as_str().unwrap_or("unknown error");
        if let Some(notice) = notice_text {
            bail!("Quark Drive upload failed (code={code}): {msg}\n{notice}");
        }
        bail!("Quark Drive upload failed (code={code}): {msg}");
    }

    let data = &res["data"];
    let file_names = data["fileNames"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let fids = data["fids"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let total_size = data["totalSize"].as_u64().unwrap_or(0);
    let full_path = data["fullPath"].as_str().unwrap_or("").to_string();
    let instant_upload = data["instantUpload"].as_bool().unwrap_or(false);

    Ok(QuarkUploadResult {
        file_names,
        fids,
        total_size,
        full_path,
        instant_upload,
        notice_text,
    })
}

/// Upload one or more local files to Quark Drive via the official CLI.
pub async fn upload_to_quark(
    cli_path: &Path,
    files: &[&Path],
    parent_fid: Option<&str>,
    session_input: Option<&str>,
    session_id: Option<&str>,
) -> Result<QuarkUploadResult> {
    if files.is_empty() {
        bail!("no files provided for Quark Drive upload");
    }
    for f in files {
        if !f.exists() {
            bail!("upload file does not exist: {}", f.display());
        }
    }

    let mut cmd = Command::new("node");
    cmd.arg(cli_path).arg("upload");
    for f in files {
        cmd.arg(f);
    }
    if let Some(pfid) = parent_fid {
        if !pfid.trim().is_empty() {
            cmd.arg("--parent-fid").arg(pfid.trim());
        }
    }
    if let Some(si) = session_input {
        if !si.is_empty() {
            cmd.arg("--session-input").arg(si);
        }
    }
    if let Some(sid) = session_id {
        if !sid.is_empty() {
            cmd.arg("--session-id").arg(sid);
        }
    }

    let output = cmd
        .output()
        .await
        .with_context(|| format!("failed executing node {}", cli_path.display()))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if stdout.trim().is_empty() && !output.status.success() {
        bail!("Quark Drive CLI exited with {}: {stderr}", output.status);
    }

    parse_upload_ndjson(&stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_successful_quark_upload_ndjson() {
        let sample = r#"
{"msg":"进行中","data":{"current":50,"total":100,"percent":50},"action":"upload","type":"progress"}
{"code":0,"msg":"上传成功","data":{"recordId":"r1","fileId":"fid_123","fileName":"demo.mp4","fileSize":1024,"instantUpload":false},"action":"upload","type":"list"}
{"code":0,"msg":"成功","data":{"fileNames":["demo.mp4"],"fileCount":1,"totalSize":1024,"fids":["fid_123"],"successCount":1,"instantUpload":false,"instantUploadCount":0,"fullPath":"夸克网盘/视频"},"action":"upload","type":"result"}
"#;
        let parsed = parse_upload_ndjson(sample).unwrap();
        assert_eq!(parsed.file_names, vec!["demo.mp4"]);
        assert_eq!(parsed.fids, vec!["fid_123"]);
        assert_eq!(parsed.total_size, 1024);
        assert_eq!(parsed.full_path, "夸克网盘/视频");
        assert!(!parsed.instant_upload);
        assert_eq!(parsed.notice_text, None);
    }

    #[test]
    fn surfaces_error_code_and_notice_from_quark_ndjson() {
        let sample = r#"{"code":-100,"msg":"未授权","notice":{"kind":"member_hint","text":"请先登录"},"action":"upload","type":"result"}"#;
        let err = parse_upload_ndjson(sample).unwrap_err().to_string();
        assert!(err.contains("-100"));
        assert!(err.contains("未授权"));
        assert!(err.contains("请先登录"));
    }
}
