use crate::analyze::{estimate_cost, summarize, SummaryReport};
use crate::counting::fast_hash_pair;
use crate::model::CallRecord;
use crate::segment::{fast_char_count, format_with_commas, safe_char_prefix};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fmt::Write as _;

pub const CSV_COLUMNS: &[&str] = &[
    "row_type",
    "session",
    "turn",
    "call_index",
    "call_id",
    "timestamp",
    "model",
    "provider",
    "step",
    "step_label",
    "turns_count",
    "calls_count",
    "input_total",
    "cached_tokens",
    "output_tokens",
    "system_tokens",
    "history_tokens",
    "history_user_tokens",
    "history_assistant_tokens",
    "user_prompt_tokens",
    "tools_schema_tokens",
    "tool_def_tokens",
    "tool_call_tokens",
    "tool_result_tokens",
    "response_schema_tokens",
    "other_tokens",
    "residual_tokens",
    "latency_ms",
    "status",
    "system_prompt",
    "conversation_history",
    "user_prompt",
    "tools_schema",
    "assistant_response",
    "cache_write_tokens",
    "reasoning_tokens",
];

pub fn kind_label(kind: &str) -> &str {
    if crate::analyze::is_korean_locale() {
        return match kind {
            "system" => "시스템 프롬프트 (System prompt)",
            "history_user" => "대화 이력: 사용자 (History: user)",
            "history_assistant" => "대화 이력: 어시스턴트 (History: assistant)",
            "user_prompt" => "현재 사용자 프롬프트 (Current user prompt)",
            "tool_def" => "도구 정의 (Tool definitions)",
            "tool_call" => "도구 호출 (Tool calls)",
            "tool_result" => "도구 실행 결과 (Tool results)",
            "attachment" => "첨부 파일/이미지 (Attachments)",
            "response_schema" => "응답 스키마 (Response schema)",
            "raw_prompt" => "원시 프롬프트 (Raw prompt)",
            "other" => "기타/추론 요약 (Other)",
            "residual" => "미귀속 오버헤드 (Unattributed)",
            _ => kind,
        };
    }
    match kind {
        "system" => "System prompt",
        "history_user" => "History: user turns",
        "history_assistant" => "History: assistant turns",
        "user_prompt" => "Current user prompt",
        "tool_def" => "Tools: definitions",
        "tool_call" => "Tools: calls",
        "tool_result" => "Tools: results",
        "attachment" => "Attachments (uncounted)",
        "response_schema" => "Response schema",
        "raw_prompt" => "Raw prompt (not split)",
        "other" => "Other",
        "residual" => "Unattributed (template/hidden)",
        other => other,
    }
}

pub fn kind_color_hex(kind: &str) -> &'static str {
    match kind {
        "system" => "#245e63",
        "tool_def" => "#5b4b8a",
        "tool_call" => "#7c5295",
        "tool_result" => "#a84268",
        "history_user" => "#2b6cb0",
        "history_assistant" => "#4a89bd",
        "user_prompt" => "#296e48",
        "response_schema" => "#b76e1f",
        "raw_prompt" => "#287872",
        "attachment" => "#647078",
        "other" => "#848e95",
        "residual" => "#b8b4a9",
        _ => "#848e95",
    }
}

fn ansi_code(tag: &str) -> &'static str {
    match tag {
        "system" => "\x1b[38;5;63m",
        "tool_def" => "\x1b[38;5;135m",
        "tool_call" => "\x1b[38;5;171m",
        "tool_result" => "\x1b[38;5;204m",
        "history_user" => "\x1b[38;5;39m",
        "history_assistant" => "\x1b[38;5;75m",
        "user_prompt" => "\x1b[38;5;42m",
        "response_schema" => "\x1b[38;5;214m",
        "raw_prompt" => "\x1b[38;5;37m",
        "residual" => "\x1b[38;5;245m",
        "high" => "\x1b[1;31m",
        "medium" => "\x1b[1;33m",
        "low" => "\x1b[1;36m",
        "info" => "\x1b[1;34m",
        "bold" => "\x1b[1m",
        "dim" => "\x1b[2m",
        "reset" => "\x1b[0m",
        _ => "",
    }
}

pub fn fmt_num(n: i64) -> String {
    let abs = n.unsigned_abs() as usize;
    let s = format_with_commas(abs);
    if n < 0 {
        format!("-{s}")
    } else {
        s
    }
}

pub fn fmt_usize(n: usize) -> String {
    format_with_commas(n)
}

fn ascii_bar(share: f64, width: usize) -> String {
    let clamped = share.clamp(0.0, 1.0);
    let n = ((clamped * (width as f64)).round() as usize).min(width);
    format!("{}{}", "#".repeat(n), ".".repeat(width - n))
}

pub fn utf8_ok() -> bool {
    for var in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(v) = std::env::var(var) {
            let vl = v.trim().to_ascii_lowercase();
            if !vl.is_empty() {
                return !(vl == "c" || vl == "posix" || vl.contains("ascii"));
            }
        }
    }
    true
}

fn ubo_bar(share: f64, width: usize, unicode_ok: bool) -> String {
    if !unicode_ok {
        return ascii_bar(share, width);
    }
    const BLOCKS: &[char] = &[' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
    let clamped = share.clamp(0.0, 1.0);
    let total_eighths = (clamped * (width as f64) * 8.0).round() as usize;
    let full = (total_eighths / 8).min(width);
    let rem = total_eighths % 8;
    let mut bar = "█".repeat(full);
    let mut used = full;
    if rem > 0 && full < width {
        bar.push(BLOCKS[rem]);
        used += 1;
    }
    if used < width {
        bar.push_str(&"░".repeat(width - used));
    }
    bar
}

pub fn preview_line(text: &str, limit: usize) -> String {
    if text.is_empty() || limit == 0 {
        return String::new();
    }
    let (sample, _) = safe_char_prefix(text, limit * 3);
    let clean: String = sample.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean_chars = fast_char_count(&clean);
    if clean_chars > limit {
        let (pref, _) = safe_char_prefix(&clean, limit.saturating_sub(1));
        format!("{pref}…")
    } else {
        clean
    }
}

pub fn indent_block(text: &str, prefix: &str, max_lines: usize, max_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let orig_chars = fast_char_count(text);
    let trimmed = text.trim();
    let (clipped, clipped_chars) = safe_char_prefix(trimmed, max_chars);
    let mut truncated = clipped_chars > max_chars;
    let mut raw_lines: Vec<&str> = clipped.lines().collect();
    if raw_lines.len() > max_lines {
        raw_lines.truncate(max_lines);
        truncated = true;
    }
    let mut out: Vec<String> = raw_lines
        .into_iter()
        .map(|ln| format!("{prefix}{ln}"))
        .collect();
    if truncated {
        out.push(format!(
            "{prefix}... ({} chars total; see HTML dashboard or --full-prompts for full text)",
            fmt_usize(orig_chars)
        ));
    }
    out
}

pub fn render_cost(records: &[CallRecord], prices: &Map<String, Value>) -> String {
    let c = estimate_cost(records, prices);
    let mut line = format!(
        "Estimated cost: {:.4} (currency units of your price file; prices change, treat as an estimate)",
        c.total
    );
    if !c.models_without_price.is_empty() {
        line.push_str(&format!(
            "\n  no price for: {}",
            c.models_without_price.join(", ")
        ));
    }
    line
}

pub fn render_compare(result: &Value) -> String {
    let req_b = result
        .get("requests")
        .and_then(|r| r.get("before"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let req_a = result
        .get("requests")
        .and_then(|r| r.get("after"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let mut lines = vec![format!("Requests: before {req_b}, after {req_a}")];
    for (key, title) in [
        ("input_per_request", "Input tokens per request"),
        ("output_per_request", "Output tokens per request"),
        ("calls_per_request", "LLM calls per request"),
        ("latency_ms_per_request", "Latency (ms) per request"),
    ] {
        let Some(m) = result.get("metrics").and_then(|o| o.get(key)) else {
            continue;
        };
        let Some(diff) = m.get("diff").and_then(|v| v.as_f64()) else {
            lines.push(format!("{title}: not enough data"));
            continue;
        };
        let b_mean = m.get("before_mean").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let a_mean = m.get("after_mean").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let ci = m.get("ci95").and_then(|v| v.as_array());
        let (ci0, ci1) = ci
            .map(|arr| {
                (
                    arr.first().and_then(|v| v.as_f64()).unwrap_or(0.0),
                    arr.get(1).and_then(|v| v.as_f64()).unwrap_or(0.0),
                )
            })
            .unwrap_or((0.0, 0.0));
        let rel = m
            .get("relative_change_pct")
            .and_then(|v| v.as_f64())
            .map(|p| format!("{p:+.1}%"))
            .unwrap_or_else(|| "n/a".to_string());
        let sig = m
            .get("significant")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let verdict = if sig { "significant" } else { "within noise" };
        lines.push(format!(
            "{title}: {b_mean:.1} -> {a_mean:.1}  ({rel}; diff {diff:+.1}, 95% CI {ci0:+.1} to {ci1:+.1}; {verdict})"
        ));
    }
    if let Some(paired) = result.get("paired").and_then(|v| v.as_object()) {
        let matched = paired
            .get("matched_sessions")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let pdiff = paired
            .get("input_diff_mean")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let sig = paired
            .get("significant")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        lines.push(format!(
            "Paired sessions ({matched} matched): mean input delta {pdiff:+.1} ({})",
            if sig { "significant" } else { "within noise" }
        ));
    }
    if let Some(qg) = result.get("quality_guardrail").and_then(|v| v.as_object()) {
        let eb = qg.get("before_error_rate").and_then(|v| v.as_f64()).unwrap_or(0.0) * 100.0;
        let ea = qg.get("after_error_rate").and_then(|v| v.as_f64()).unwrap_or(0.0) * 100.0;
        lines.push(format!("Quality guardrail (HTTP/call error rate): {eb:.1}% -> {ea:.1}%"));
    }
    if !result
        .get("reliable")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        lines.push(
            "Warning: fewer than 5 requests on a side; the interval is not reliable. Repeat runs on a fixed task set."
                .to_string(),
        );
    }
    lines.push(
        "Reminder: report task success next to cost; fewer tokens only count if quality held."
            .to_string(),
    );
    lines.join("\n")
}

pub fn render_text(
    records: &[CallRecord],
    gap_s: f64,
    full_prompts: bool,
    summary_opt: Option<&SummaryReport>,
) -> String {
    if records.is_empty() {
        return "No LLM calls recorded.".to_string();
    }
    let owned_s;
    let s = match summary_opt {
        Some(su) => su,
        None => {
            owned_s = summarize(records, gap_s);
            &owned_s
        }
    };
    let total = s.input_total.max(1) as f64;
    let mut lines = vec![
        format!(
            "Sessions: {}   Turns: {}   Calls: {}   Input tokens: {}   Output tokens: {}   Cached input: {}",
            s.sessions.len(),
            s.turns.len(),
            s.calls,
            fmt_num(s.input_total),
            fmt_num(s.output_total),
            fmt_num(s.cached_total),
        ),
        format!(
            "First call input (fixed overhead): {}   Median input per call: {}",
            fmt_num(s.first_call_input),
            fmt_num(s.median_input)
        ),
    ];
    if !s.fan_out.is_empty() {
        let mut fo = s.fan_out.clone();
        fo.sort_unstable();
        let med_fo = fo[fo.len() / 2];
        let max_fo = *fo.last().unwrap_or(&0);
        lines.push(format!(
            "LLM calls per request (gap-based grouping): median {med_fo}, max {max_fo}, requests {}",
            fo.len()
        ));
    }
    lines.push(String::new());
    lines.push("Input token breakdown".to_string());
    lines.push("---------------------".to_string());
    for kind in &s.kinds_order {
        let v = s.by_kind.get(kind).copied().unwrap_or(0);
        if v != 0 {
            let share = (v as f64) / total;
            lines.push(format!(
                "{:<32}{:>12}  {:5.1}%  {}",
                kind_label(kind),
                fmt_num(v),
                100.0 * share,
                ascii_bar(share, 24)
            ));
        }
    }
    if !s.sessions.is_empty() {
        lines.extend([
            String::new(),
            "Per-session summary".to_string(),
            "-------------------".to_string(),
            format!(
                "{:<9}{:>6}{:>7}{:>11}{:>11}{:>11}{:>11}{:>12}{:>11}{:>9}",
                "session",
                "turns",
                "calls",
                "system",
                "history",
                "user",
                "tools/sch",
                "input",
                "cached",
                "output"
            ),
        ]);
        for sess in &s.sessions {
            lines.push(format!(
                "{:<9}{:>6}{:>7}{:>11}{:>11}{:>11}{:>11}{:>12}{:>11}{:>9}",
                sess.session,
                sess.turns_count,
                sess.calls_count,
                fmt_num(sess.system),
                fmt_num(sess.history),
                fmt_num(sess.user_prompt),
                fmt_num(sess.tools_schema),
                fmt_num(sess.input_total),
                fmt_num(sess.cached_total),
                fmt_num(sess.output_total)
            ));
        }
    }
    if !s.turns.is_empty() {
        lines.extend([
            String::new(),
            "Per-turn breakdown (System / History / User Prompt / Tools & Schema)".to_string(),
            "--------------------------------------------------------------------".to_string(),
            format!(
                "{:<9}{:>6}{:>11}{:>11}{:>11}{:>11}{:>12}{:>11}{:>9}",
                "turn", "calls", "system", "history", "user", "tools/sch", "input", "cached", "output"
            ),
        ]);
        for t in &s.turns {
            let tag = format!("{}·T{}", t.session, t.turn);
            lines.push(format!(
                "{:<9}{:>6}{:>11}{:>11}{:>11}{:>11}{:>12}{:>11}{:>9}",
                tag,
                t.calls_count,
                fmt_num(t.system),
                fmt_num(t.history),
                fmt_num(t.user_prompt),
                fmt_num(t.tools_schema),
                fmt_num(t.input_total),
                fmt_num(t.cached_total),
                fmt_num(t.output_total)
            ));
            if !t.user_text.is_empty() {
                lines.push(format!("    User prompt: {}", preview_line(&t.user_text, 100)));
            }
            if !t.history_text.is_empty() {
                lines.push(format!(
                    "    History:     {}",
                    preview_line(&t.history_text, 100)
                ));
            }
            if !t.response_text.is_empty() {
                lines.push(format!(
                    "    Assistant:   {}",
                    preview_line(&t.response_text, 100)
                ));
            }
        }
    }
    if !s.call_details.is_empty() {
        lines.extend([
            String::new(),
            "Per-call breakdown".to_string(),
            "------------------".to_string(),
            format!(
                "{:<4}{:<8}{:<22}{:>9}{:>9}{:>9}{:>10}{:>10}{:>9}{:>7}",
                "#", "turn", "model", "system", "history", "user", "tools/sch", "input", "cached", "out"
            ),
        ]);
        for cd in s.call_details.iter().take(40) {
            let tag = format!("{}·T{}", cd.session, cd.turn);
            let m_trunc: String = cd.model.chars().take(20).collect();
            lines.push(format!(
                "#{:<3}{:<8}{:<22}{:>9}{:>9}{:>9}{:>10}{:>10}{:>9}{:>7}",
                cd.index,
                tag,
                m_trunc,
                fmt_num(cd.system),
                fmt_num(cd.history),
                fmt_num(cd.user_prompt),
                fmt_num(cd.tools_schema),
                fmt_num(cd.input_total),
                fmt_num(cd.cached),
                fmt_num(cd.output)
            ));
        }
    }
    if s.steps.len() > 1 || (s.steps.first().map(|st| st.step.as_str()) != Some("(no sy") && !s.steps.is_empty()) {
        lines.extend([
            String::new(),
            "Per-step token map (steps identified by system prompt)".to_string(),
            "------------------------------------------------------".to_string(),
            format!(
                "{:<8}{:<28}{:>6}{:>12}{:>12}",
                "step", "label", "calls", "input", "fixed/call"
            ),
        ]);
        for st in s.steps.iter().take(12) {
            let lbl: String = st
                .label
                .as_deref()
                .or(st.model.as_deref())
                .unwrap_or("-")
                .chars()
                .take(26)
                .collect();
            lines.push(format!(
                "{:<8}{:<28}{:>6}{:>12}{:>12}",
                st.step,
                lbl,
                st.calls,
                fmt_num(st.input),
                fmt_num(st.fixed_per_call)
            ));
        }
    }
    if s.endpoints.len() > 1
        || (s.endpoints.first().map(|e| e.class.as_str()) != Some("unknown")
            && !s.endpoints.is_empty())
    {
        lines.extend([
            String::new(),
            "Endpoints (by detected API and host class)".to_string(),
            "------------------------------------------".to_string(),
            format!(
                "{:<26}{:<24}{:<16}{:>6}{:>12}",
                "host", "class", "api", "calls", "input"
            ),
        ]);
        for e in s.endpoints.iter().take(12) {
            let who_raw = e.host.clone().unwrap_or_else(|| {
                if e.id.is_empty() {
                    "-".to_string()
                } else {
                    format!("#{}", e.id)
                }
            });
            let who: String = who_raw.chars().take(24).collect();
            let cls: String = e.class.chars().take(22).collect();
            lines.push(format!(
                "{:<26}{:<24}{:<16}{:>6}{:>12}",
                who,
                cls,
                e.api,
                e.calls,
                fmt_num(e.input)
            ));
        }
    }
    let has_prompts = s.call_details.iter().any(|cd| {
        !cd.prompts.system.is_empty()
            || !cd.prompts.history.is_empty()
            || !cd.prompts.user_prompt.is_empty()
            || !cd.prompts.tools_schema.is_empty()
            || !cd.prompts.response.is_empty()
    });
    if has_prompts {
        let max_l = if full_prompts { 10_000 } else { 10 };
        let max_c = if full_prompts { 100_000 } else { 700 };
        lines.extend([
            String::new(),
            "Captured prompt & response contents".to_string(),
            "-----------------------------------".to_string(),
        ]);
        for cd in s.call_details.iter().take(20) {
            let p = &cd.prompts;
            if p.system.is_empty()
                && p.history.is_empty()
                && p.user_prompt.is_empty()
                && p.tools_schema.is_empty()
                && p.response.is_empty()
            {
                continue;
            }
            let proc_tag = match (&cd.comm, cd.pid) {
                (Some(cm), Some(p)) => format!(" | {cm}:{p}"),
                (Some(cm), None) => format!(" | {cm}"),
                (None, Some(p)) => format!(" | pid:{p}"),
                (None, None) => String::new(),
            };
            lines.push(format!(
                "  Call #{} ({}·T{} | {} | step {}{})",
                cd.index, cd.session, cd.turn, cd.model, cd.step, proc_tag
            ));
            for (val, title) in [
                (&p.system, format!("System Prompt ({} tok)", fmt_num(cd.system))),
                (
                    &p.history,
                    format!("Conversation History ({} tok)", fmt_num(cd.history)),
                ),
                (
                    &p.user_prompt,
                    format!("User Prompt ({} tok)", fmt_num(cd.user_prompt)),
                ),
                (
                    &p.tools_schema,
                    format!("Tools & Schema ({} tok)", fmt_num(cd.tools_schema)),
                ),
                (
                    &p.response,
                    format!("Assistant Output ({} tok)", fmt_num(cd.output)),
                ),
            ] {
                if !val.is_empty() {
                    lines.push(format!("    [{title}]"));
                    lines.extend(indent_block(val, "      ", max_l, max_c));
                }
            }
        }
    }
    if !s.findings.is_empty() {
        lines.extend([String::new(), "Findings".to_string(), "--------".to_string()]);
        for f in &s.findings {
            lines.push(format!("[{}] {}", f.severity, f.text));
            lines.push(format!("        see {}", f.see));
        }
    }
    lines.push(String::new());
    lines.push(
        "Note: segment counts are local estimates; 'Unattributed' is reported input minus counted segments."
            .to_string(),
    );
    lines.join("\n")
}

pub fn render_pretty(
    records: &[CallRecord],
    gap_s: f64,
    color: bool,
    prices: Option<&Map<String, Value>>,
    full_prompts: bool,
    summary_opt: Option<&SummaryReport>,
) -> String {
    if records.is_empty() {
        return "No LLM calls recorded.".to_string();
    }
    let c = |tag: &str, text: &str| -> String {
        if color {
            format!("{}{}{}", ansi_code(tag), text, ansi_code("reset"))
        } else {
            text.to_string()
        }
    };
    let owned_s;
    let s = match summary_opt {
        Some(su) => su,
        None => {
            owned_s = summarize(records, gap_s);
            &owned_s
        }
    };
    let total = s.input_total.max(1) as f64;
    let cache_pct = if s.input_total > 0 {
        100.0 * (s.cached_total as f64) / total
    } else {
        0.0
    };
    let mut fo = s.fan_out.clone();
    fo.sort_unstable();
    let med_fo = if fo.is_empty() { 0 } else { fo[fo.len() / 2] };
    let max_fo = fo.last().copied().unwrap_or(0);

    let u_ok = utf8_ok();
    let rule = if u_ok { "─" } else { "-" }.repeat(92);
    let top = if u_ok {
        format!("╭{}╮", "─".repeat(90))
    } else {
        format!("+{}+", "-".repeat(90))
    };
    let ko = crate::analyze::is_korean_locale();
    let mid = if ko {
        "│  tokprof — LLM 토큰 프로파일 (세션별 · 턴별 · 프롬프트 인스펙터)                        │"
    } else if u_ok {
        "│  tokprof — LLM Token Profile (Per-Session · Per-Turn · Prompt Inspector)                 │"
    } else {
        "|  tokprof - LLM Token Profile (Per-Session / Per-Turn / Prompt Inspector)                 |"
    };
    let bot = if u_ok {
        format!("╰{}╯", "─".repeat(90))
    } else {
        format!("+{}+", "-".repeat(90))
    };

    let mut lines = vec![
        c("bold", &top),
        c("bold", mid),
        c("bold", &bot),
        format!(
            "  Sessions: {}   Turns: {}   Calls: {}   Input: {}   Output: {}   Cached: {} ({cache_pct:.1}%)",
            c("bold", &fmt_usize(s.sessions.len())),
            c("bold", &fmt_usize(s.turns.len())),
            c("bold", &fmt_usize(s.calls)),
            c("bold", &fmt_num(s.input_total)),
            c("bold", &fmt_num(s.output_total)),
            c("bold", &fmt_num(s.cached_total)),
        ),
        format!(
            "  First-call overhead: {} tok   Median input/call: {} tok   Fan-out: median {med_fo}, max {max_fo} calls/turn",
            fmt_num(s.first_call_input),
            fmt_num(s.median_input)
        ),
    ];
    if s.reasoning_total > 0 || s.cache_write_total > 0 {
        lines.push(format!(
            "  Reasoning output: {} tok   Cache write: {} tok",
            fmt_num(s.reasoning_total),
            fmt_num(s.cache_write_total)
        ));
    }
    if let Some(pmap) = prices {
        lines.push(format!("  {}", render_cost(records, pmap)));
    }
    lines.push(String::new());
    lines.push(c("bold", "  1. Input token breakdown (total)"));
    lines.push(format!("  {rule}"));
    for kind in &s.kinds_order {
        let v = s.by_kind.get(kind).copied().unwrap_or(0);
        if v != 0 {
            let share = (v as f64) / total;
            let bar = c(kind, &ubo_bar(share, 26, u_ok));
            lines.push(format!(
                "  {:<32}{:>12}  {:5.1}%  {bar}",
                kind_label(kind),
                fmt_num(v),
                100.0 * share
            ));
        }
    }

    if !s.sessions.is_empty() {
        lines.extend([
            String::new(),
            c(
                "bold",
                "  2. Per-Session breakdown (System Prompt / Conv History / User Prompt / Tools & Schema)",
            ),
            format!("  {rule}"),
            format!(
                "  {:<9}{:>6}{:>7}{:>11}{:>11}{:>13}{:>14}{:>12}{:>10}{:>8}",
                "session",
                "turns",
                "calls",
                "system",
                "history",
                "user_prompt",
                "tools/schema",
                "total_in",
                "cached",
                "output"
            ),
        ]);
        for sess in &s.sessions {
            lines.push(format!(
                "  {:<9}{:>6}{:>7}{:>11}{:>11}{:>13}{:>14}{:>12}{:>10}{:>8}",
                sess.session,
                sess.turns_count,
                sess.calls_count,
                fmt_num(sess.system),
                fmt_num(sess.history),
                fmt_num(sess.user_prompt),
                fmt_num(sess.tools_schema),
                fmt_num(sess.input_total),
                fmt_num(sess.cached_total),
                fmt_num(sess.output_total),
            ));
        }
    }

    if !s.turns.is_empty() {
        lines.extend([
            String::new(),
            c(
                "bold",
                "  3. Per-Turn breakdown & prompt summary (System / History / User Prompt / Tools & Schema)",
            ),
            format!("  {rule}"),
            format!(
                "  {:<10}{:>6}{:>11}{:>11}{:>13}{:>14}{:>12}{:>10}{:>8}",
                "turn",
                "calls",
                "system",
                "history",
                "user_prompt",
                "tools/schema",
                "total_in",
                "cached",
                "output"
            ),
        ]);
        for t in &s.turns {
            let tag = format!("{}·T{}", t.session, t.turn);
            lines.push(format!(
                "  {:<10}{:>6}{:>11}{:>11}{:>13}{:>14}{:>12}{:>10}{:>8}",
                tag,
                t.calls_count,
                fmt_num(t.system),
                fmt_num(t.history),
                fmt_num(t.user_prompt),
                fmt_num(t.tools_schema),
                fmt_num(t.input_total),
                fmt_num(t.cached_total),
                fmt_num(t.output_total)
            ));
            if !t.user_text.is_empty() {
                lines.push(format!(
                    "     {} {}",
                    c("user_prompt", "User prompt:"),
                    preview_line(&t.user_text, 105)
                ));
            }
            if !t.history_text.is_empty() {
                lines.push(format!(
                    "     {} {}",
                    c("history_user", "Conv history:"),
                    preview_line(&t.history_text, 105)
                ));
            }
            if !t.response_text.is_empty() {
                lines.push(format!(
                    "     {} {}",
                    c("dim", "Assistant:"),
                    preview_line(&t.response_text, 105)
                ));
            }
        }
    }

    if !s.call_details.is_empty() {
        lines.extend([
            String::new(),
            c("bold", "  4. Per-Call breakdown"),
            format!("  {rule}"),
            format!(
                "  {:<5}{:<9}{:<23}{:>10}{:>10}{:>10}{:>11}{:>11}{:>9}{:>7}",
                "#", "turn", "model", "system", "history", "user", "tools/sch", "total_in", "cached", "out"
            ),
        ]);
        for cd in s.call_details.iter().take(40) {
            let tag = format!("{}·T{}", cd.session, cd.turn);
            let m_trunc: String = cd.model.chars().take(21).collect();
            lines.push(format!(
                "  #{:<4}{:<9}{:<23}{:>10}{:>10}{:>10}{:>11}{:>11}{:>9}{:>7}",
                cd.index,
                tag,
                m_trunc,
                fmt_num(cd.system),
                fmt_num(cd.history),
                fmt_num(cd.user_prompt),
                fmt_num(cd.tools_schema),
                fmt_num(cd.input_total),
                fmt_num(cd.cached),
                fmt_num(cd.output)
            ));
        }
    }

    let has_prompts = s.call_details.iter().any(|cd| {
        !cd.prompts.system.is_empty()
            || !cd.prompts.history.is_empty()
            || !cd.prompts.user_prompt.is_empty()
            || !cd.prompts.response.is_empty()
    });
    if has_prompts {
        let max_l = if full_prompts { 10_000 } else { 8 };
        let max_c = if full_prompts { 100_000 } else { 600 };
        lines.extend([
            String::new(),
            c("bold", "  5. Captured Prompt & Response Inspector"),
            format!("  {rule}"),
        ]);
        for cd in s.call_details.iter().take(25) {
            let p = &cd.prompts;
            if p.system.is_empty()
                && p.history.is_empty()
                && p.user_prompt.is_empty()
                && p.response.is_empty()
            {
                continue;
            }
            let proc_tag = match (&cd.comm, cd.pid) {
                (Some(cm), Some(p)) => format!(" · {cm}:{p}"),
                (Some(cm), None) => format!(" · {cm}"),
                (None, Some(p)) => format!(" · pid:{p}"),
                (None, None) => String::new(),
            };
            lines.push(c(
                "bold",
                &format!(
                    "  ▸ Call #{} ({} · Turn {} · {} · step {}{})",
                    cd.index, cd.session, cd.turn, cd.model, cd.step, proc_tag
                ),
            ));
            if !p.system.is_empty() {
                lines.push(c(
                    "system",
                    &format!("    [System Prompt · {} tokens]", fmt_num(cd.system)),
                ));
                lines.extend(indent_block(&p.system, "      ", max_l, max_c));
            }
            if !p.history.is_empty() {
                lines.push(c(
                    "history_user",
                    &format!("    [Conversation History · {} tokens]", fmt_num(cd.history)),
                ));
                lines.extend(indent_block(&p.history, "      ", max_l, max_c));
            }
            if !p.user_prompt.is_empty() {
                lines.push(c(
                    "user_prompt",
                    &format!("    [User Prompt · {} tokens]", fmt_num(cd.user_prompt)),
                ));
                lines.extend(indent_block(&p.user_prompt, "      ", max_l, max_c));
            }
            if !p.tools_schema.is_empty() && full_prompts {
                lines.push(c(
                    "tool_def",
                    &format!(
                        "    [Tools & Schema · {} tokens]",
                        fmt_num(cd.tools_schema)
                    ),
                ));
                lines.extend(indent_block(&p.tools_schema, "      ", max_l, max_c));
            }
            if !p.response.is_empty() {
                lines.push(c(
                    "dim",
                    &format!("    [Assistant Output · {} tokens]", fmt_num(cd.output)),
                ));
                lines.extend(indent_block(&p.response, "      ", max_l, max_c));
            }
        }
    }

    if !s.findings.is_empty() {
        lines.extend([
            String::new(),
            c("bold", "  Findings & recommendations"),
            format!("  {rule}"),
        ]);
        for f in &s.findings {
            let badge = c(&f.severity, &format!("[{}]", f.severity.to_ascii_uppercase()));
            lines.push(format!("  {badge} {}", f.text));
            lines.push(c("dim", &format!("         -> {}", f.see)));
        }
    }
    lines.push(String::new());
    lines.push(c(
        "dim",
        "  Note: segment counts are local estimates; 'Unattributed' is reported input minus counted segments.",
    ));
    lines.join("\n")
}

fn md_cell(s: &str) -> String {
    s.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn md_escape_inline(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace(['\r', '\n'], " ")
}

pub fn render_markdown(
    records: &[CallRecord],
    gap_s: f64,
    summary_opt: Option<&SummaryReport>,
) -> String {
    if records.is_empty() {
        return "No LLM calls recorded.".to_string();
    }
    let owned_s;
    let s = match summary_opt {
        Some(su) => su,
        None => {
            owned_s = summarize(records, gap_s);
            &owned_s
        }
    };
    let total = s.input_total.max(1) as f64;
    let mut md = vec![
        "# Token profile".to_string(),
        String::new(),
        format!(
            "- Sessions: **{}**, turns: **{}**, calls: **{}**",
            s.sessions.len(),
            s.turns.len(),
            s.calls
        ),
        format!(
            "- Input tokens: **{}**, output tokens: **{}**, cached input: **{}**",
            fmt_num(s.input_total),
            fmt_num(s.output_total),
            fmt_num(s.cached_total)
        ),
    ];
    if s.reasoning_total > 0 || s.cache_write_total > 0 {
        md.push(format!(
            "- Reasoning tokens: **{}**, cache write tokens: **{}**",
            fmt_num(s.reasoning_total),
            fmt_num(s.cache_write_total)
        ));
    }
    md.extend([
        format!(
            "- First call input (fixed overhead): **{}**",
            fmt_num(s.first_call_input)
        ),
        String::new(),
        "## Input token breakdown".to_string(),
        String::new(),
        "| Component | Tokens | Share |".to_string(),
        "|-----------|-------:|------:|".to_string(),
    ]);
    for kind in &s.kinds_order {
        let v = s.by_kind.get(kind).copied().unwrap_or(0);
        if v != 0 {
            md.push(format!(
                "| {} | {} | {:.1}% |",
                md_cell(kind_label(kind)),
                fmt_num(v),
                100.0 * (v as f64) / total
            ));
        }
    }
    if !s.sessions.is_empty() {
        md.extend([
            String::new(),
            "## Per-session summary".to_string(),
            String::new(),
            "| Session | Turns | Calls | System | History | User | Tools | Input | Cached | Output |".to_string(),
            "|---------|------:|------:|-------:|--------:|-----:|------:|------:|-------:|-------:|".to_string(),
        ]);
        for sess in s.sessions.iter().take(20) {
            md.push(format!(
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                md_cell(&sess.session),
                sess.turns_count,
                sess.calls_count,
                fmt_num(sess.system),
                fmt_num(sess.history),
                fmt_num(sess.user_prompt),
                fmt_num(sess.tools_schema),
                fmt_num(sess.input_total),
                fmt_num(sess.cached_total),
                fmt_num(sess.output_total),
            ));
        }
    }
    if s.endpoints.len() > 1
        || (s.endpoints.first().map(|e| e.class.as_str()) != Some("unknown")
            && !s.endpoints.is_empty())
    {
        md.extend([
            String::new(),
            "## Endpoints".to_string(),
            String::new(),
            "| Host | Class | API | Calls | Input tokens |".to_string(),
            "|------|-------|-----|------:|-------------:|".to_string(),
        ]);
        for e in s.endpoints.iter().take(12) {
            let who = e.host.clone().unwrap_or_else(|| {
                if e.id.is_empty() {
                    "-".to_string()
                } else {
                    format!("#{}", e.id)
                }
            });
            md.push(format!(
                "| {} | {} | {} | {} | {} |",
                md_cell(&who),
                md_cell(&e.class),
                md_cell(&e.api),
                e.calls,
                fmt_num(e.input)
            ));
        }
    }
    if !s.findings.is_empty() {
        md.extend([String::new(), "## Findings".to_string(), String::new()]);
        for f in &s.findings {
            let safe_url = f.see.replace(['(', ')', ' ', '\r', '\n'], "");
            md.push(format!(
                "- **{}**: {} ([guide]({}))",
                md_escape_inline(&f.severity),
                md_escape_inline(&f.text),
                safe_url
            ));
        }
    }
    md.join("\n")
}

pub fn render_json(
    records: &[CallRecord],
    gap_s: f64,
    summary_opt: Option<&SummaryReport>,
) -> String {
    let owned_s;
    let s = match summary_opt {
        Some(su) => su,
        None => {
            owned_s = summarize(records, gap_s);
            &owned_s
        }
    };
    match serde_json::to_string_pretty(s) {
        Ok(json) => json,
        Err(e) => {
            eprintln!("tokprof: JSON summary serialization failed: {e}");
            "{}".to_string()
        }
    }
}

fn is_csv_formula_risk(s: &str) -> bool {
    crate::hardening::needs_csv_formula_prefix(s)
}

pub fn csv_quote(val: &str) -> String {
    if val.is_empty() {
        return String::new();
    }
    let bytes = val.as_bytes();
    let mut needs_clean = false;
    let mut needs_quote = is_csv_formula_risk(val);
    for &b in bytes {
        match b {
            b'\0' | b'\r' => needs_clean = true,
            b',' | b'"' | b'\n' => needs_quote = true,
            _ => {}
        }
    }
    if !needs_clean && !needs_quote {
        return val.to_string();
    }
    let mut clean = if needs_clean {
        val.replace('\0', "")
            .replace("\r\n", "\n")
            .replace('\r', "\n")
    } else {
        val.to_string()
    };
    if is_csv_formula_risk(&clean) {
        clean.insert(0, '\'');
        needs_quote = true;
    }
    if needs_quote || clean.contains('\n') {
        if clean.contains('"') {
            format!("\"{}\"", clean.replace('"', "\"\""))
        } else {
            format!("\"{clean}\"")
        }
    } else {
        clean
    }
}

fn write_csv_cached<'a>(
    val: &'a str,
    cache: &'a mut HashMap<(u64, u64, usize), String>,
    out: &mut String,
) {
    if val.is_empty() {
        return;
    }
    if val.len() <= 64 {
        let bytes = val.as_bytes();
        if !is_csv_formula_risk(val)
            && !bytes
                .iter()
                .any(|&b| matches!(b, b'\0' | b'\r' | b',' | b'"' | b'\n'))
        {
            out.push_str(val);
            return;
        }
        out.push_str(&csv_quote(val));
        return;
    }
    let (h1, h2) = fast_hash_pair(val.as_bytes());
    let key = (h1, h2, val.len());
    if let Some(q) = cache.get(&key) {
        out.push_str(q);
        return;
    }
    let q = csv_quote(val);
    out.push_str(&q);
    cache.insert(key, q);
}

pub fn render_csv(
    records: &[CallRecord],
    gap_s: f64,
    summary_opt: Option<&SummaryReport>,
) -> String {
    let header = CSV_COLUMNS.join(",");
    if records.is_empty() {
        return header;
    }
    let owned_s;
    let s = match summary_opt {
        Some(su) => su,
        None => {
            owned_s = summarize(records, gap_s);
            &owned_s
        }
    };
    let est_row_bytes = s
        .call_details
        .first()
        .map(|c| {
            c.prompts.system.len()
                + c.prompts.tools_schema.len()
                + c.prompts.user_prompt.len()
                + c.prompts.history.len()
                + c.prompts.response.len()
                + 256
        })
        .unwrap_or(512);
    let mut out = String::with_capacity(header.len() + s.call_details.len() * est_row_bytes + 4096);
    out.push_str(&header);
    let mut cache: HashMap<(u64, u64, usize), String> = HashMap::with_capacity(64);

    for sess in &s.sessions {
        out.push_str("\nsession,");
        write_csv_cached(&sess.session, &mut cache, &mut out);
        out.push_str(",,,,,");
        write_csv_cached(&sess.models.join(","), &mut cache, &mut out);
        let _ = write!(
            out,
            ",,,,{},{},{},{},{},{},{},,,{},{},,,,,{},{},,,,,,,,,",
            sess.turns_count,
            sess.calls_count,
            sess.input_total,
            sess.cached_total,
            sess.output_total,
            sess.system,
            sess.history,
            sess.user_prompt,
            sess.tools_schema,
            sess.other,
            sess.residual
        );
    }
    for t in &s.turns {
        out.push_str("\nturn,");
        write_csv_cached(&t.session, &mut cache, &mut out);
        let _ = write!(out, ",{},,,,", t.turn);
        write_csv_cached(&t.models.join(","), &mut cache, &mut out);
        let _ = write!(
            out,
            ",,,,1,{},{},{},{},{},{},{},{},{},{},,,,,{},{},{},,,",
            t.calls_count,
            t.input_total,
            t.cached_total,
            t.output_total,
            t.system,
            t.history,
            t.history_user,
            t.history_assistant,
            t.user_prompt,
            t.tools_schema,
            t.other,
            t.residual,
            t.latency_ms,
        );
        write_csv_cached(&t.history_text, &mut cache, &mut out);
        out.push(',');
        write_csv_cached(&t.user_text, &mut cache, &mut out);
        out.push_str(",,");
        write_csv_cached(&t.response_text, &mut cache, &mut out);
        out.push_str(",,");
    }
    for cd in &s.call_details {
        let p = &cd.prompts;
        out.push_str("\ncall,");
        write_csv_cached(&cd.session, &mut cache, &mut out);
        let _ = write!(out, ",{},{},", cd.turn, cd.index);
        write_csv_cached(&cd.id, &mut cache, &mut out);
        let _ = write!(out, ",{},", cd.ts);
        write_csv_cached(&cd.model, &mut cache, &mut out);
        out.push(',');
        write_csv_cached(&cd.provider, &mut cache, &mut out);
        out.push(',');
        write_csv_cached(&cd.step, &mut cache, &mut out);
        out.push(',');
        write_csv_cached(cd.step_label.as_deref().unwrap_or(""), &mut cache, &mut out);
        let _ = write!(
            out,
            ",,1,{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},",
            cd.input_total,
            cd.cached,
            cd.output,
            cd.system,
            cd.history,
            cd.history_user,
            cd.history_assistant,
            cd.user_prompt,
            cd.tools_schema,
            cd.tool_def,
            cd.tool_call,
            cd.tool_result,
            cd.response_schema,
            cd.other,
            cd.residual,
        );
        if let Some(lat) = cd.latency_ms {
            let _ = write!(out, "{lat}");
        }
        out.push(',');
        if let Some(st) = cd.status {
            let _ = write!(out, "{st}");
        }
        out.push(',');
        write_csv_cached(&p.system, &mut cache, &mut out);
        out.push(',');
        write_csv_cached(&p.history, &mut cache, &mut out);
        out.push(',');
        write_csv_cached(&p.user_prompt, &mut cache, &mut out);
        out.push(',');
        write_csv_cached(&p.tools_schema, &mut cache, &mut out);
        out.push(',');
        write_csv_cached(&p.response, &mut cache, &mut out);
        let _ = write!(out, ",{},{}", cd.cache_write, cd.reasoning);
    }
    out
}

pub fn html_escape(s: &str) -> String {
    let bytes = s.as_bytes();
    if !bytes
        .iter()
        .any(|&b| matches!(b, b'&' | b'<' | b'>' | b'"' | b'\''))
    {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + s.len() / 8);
    let mut last = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let rep = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&#x27;",
            _ => continue,
        };
        if i > last {
            out.push_str(&s[last..i]);
        }
        out.push_str(rep);
        last = i + 1;
    }
    if last < s.len() {
        out.push_str(&s[last..]);
    }
    out
}

fn is_compact_json_array(arr: &[Value]) -> bool {
    if arr.len() > 8 {
        return false;
    }
    let mut total_chars = 2usize;
    for item in arr {
        match item {
            Value::String(s) => total_chars += s.len() + 4,
            Value::Number(n) => total_chars += n.to_string().len() + 2,
            Value::Bool(_) | Value::Null => total_chars += 6,
            _ => return false,
        }
    }
    total_chars <= 72
}

fn render_json_value_html(v: &Value, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    let inner_pad = "  ".repeat(indent + 1);
    match v {
        Value::Null => out.push_str(r#"<span class="j-kw">null</span>"#),
        Value::Bool(b) => {
            let _ = write!(out, r#"<span class="j-kw">{b}</span>"#);
        }
        Value::Number(n) => {
            let _ = write!(out, r#"<span class="j-num">{n}</span>"#);
        }
        Value::String(s) => {
            let _ = write!(out, r#"<span class="j-str">"{}"</span>"#, html_escape(s));
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                out.push_str("[]");
            } else if is_compact_json_array(arr) {
                out.push('[');
                for (i, item) in arr.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    render_json_value_html(item, 0, out);
                }
                out.push(']');
            } else {
                out.push_str("[\n");
                for (i, item) in arr.iter().enumerate() {
                    out.push_str(&inner_pad);
                    render_json_value_html(item, indent + 1, out);
                    if i + 1 < arr.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                out.push_str(&pad);
                out.push(']');
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
            } else {
                out.push_str("{\n");
                let len = map.len();
                for (i, (k, val)) in map.iter().enumerate() {
                    out.push_str(&inner_pad);
                    let _ = write!(out, r#"<span class="j-key">"{}"</span>: "#, html_escape(k));
                    render_json_value_html(val, indent + 1, out);
                    if i + 1 < len {
                        out.push(',');
                    }
                    out.push('\n');
                }
                out.push_str(&pad);
                out.push('}');
            }
        }
    }
}

fn split_leading_markers(mut s: &str) -> (Vec<String>, &str) {
    let mut badges = Vec::new();
    loop {
        let trimmed = s.trim_start();
        if trimmed.starts_with('(') {
            if let Some(end) = trimmed.find(')') {
                if end <= 28 && !trimmed[..end].contains('\n') {
                    badges.push(trimmed[1..end].to_string());
                    s = &trimmed[end + 1..];
                    continue;
                }
            }
        }
        if trimmed.starts_with('[') {
            if let Some(end) = trimmed.find(']') {
                if end <= 48 && !trimmed[..end].contains('\n') {
                    badges.push(trimmed[1..end].to_string());
                    s = &trimmed[end + 1..];
                    continue;
                }
            }
        }
        break;
    }
    (badges, s.trim())
}

pub fn format_prompt_html(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && serde_json::from_str::<Value>(trimmed).is_ok()
    {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            let mut out = String::with_capacity(trimmed.len() + 256);
            render_json_value_html(&v, 0, &mut out);
            return out;
        }
    }

    let mut blocks_html = Vec::new();
    for block in trimmed.split("\n\n") {
        let b = block.trim();
        if b.is_empty() {
            continue;
        }
        let (badges, rest) = split_leading_markers(b);
        let mut chunk = String::new();
        if !badges.is_empty() {
            chunk.push_str(r#"<div class="p-badges">"#);
            for bg in badges {
                let _ = write!(
                    chunk,
                    r#"<span class="p-badge">{}</span>"#,
                    html_escape(&bg)
                );
            }
            chunk.push_str("</div>");
        }
        if (rest.starts_with('{') || rest.starts_with('['))
            && serde_json::from_str::<Value>(rest).is_ok()
        {
            if let Ok(v) = serde_json::from_str::<Value>(rest) {
                render_json_value_html(&v, 0, &mut chunk);
                blocks_html.push(chunk);
                continue;
            }
        }
        let mut lines_out = Vec::new();
        for ln in rest.lines() {
            let tln = ln.trim();
            if tln.starts_with('#') {
                lines_out.push(format!(r#"<strong class="md-h">{}</strong>"#, html_escape(ln)));
            } else {
                lines_out.push(html_escape(ln));
            }
        }
        chunk.push_str(&lines_out.join("\n"));
        blocks_html.push(chunk);
    }
    blocks_html.join("\n\n")
}

fn format_turn_card_body_html(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), false);
    }
    let expandable = fast_char_count(trimmed) > 220 || trimmed.lines().count() > 6;
    let (badges, rest) = split_leading_markers(trimmed);
    let mut out = String::new();
    if !badges.is_empty() {
        out.push_str(r#"<div class="tc-badges">"#);
        for bg in badges {
            let _ = write!(out, r#"<span class="p-badge">{}</span>"#, html_escape(&bg));
        }
        out.push_str("</div>");
    }
    if rest.starts_with('{') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(rest) {
            let kv_expandable = map.len() > 6 || expandable;
            out.push_str(r#"<div class="tc-kv-list">"#);
            for (k, v) in map.iter() {
                let val_str = match v {
                    Value::String(s) => s.clone(),
                    Value::Bool(b) => b.to_string(),
                    Value::Number(n) => n.to_string(),
                    Value::Null => "null".to_string(),
                    other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
                };
                let is_status = k.eq_ignore_ascii_case("status") || k.eq_ignore_ascii_case("ring");
                if is_status {
                    let _ = write!(
                        out,
                        r#"<div class="tc-kv"><span class="tc-k">{}</span><span class="dp-status dp-status-ready">{}</span></div>"#,
                        html_escape(k),
                        html_escape(&val_str)
                    );
                } else {
                    let _ = write!(
                        out,
                        r#"<div class="tc-kv"><span class="tc-k">{}</span><span class="tc-v">{}</span></div>"#,
                        html_escape(k),
                        html_escape(&val_str)
                    );
                }
            }
            out.push_str("</div>");
            return (out, kv_expandable);
        }
    }
    // Multi-turn history blocks like (User/Context) ... (Assistant) ...
    if rest.contains("(Assistant)") {
        let mut parts_html = Vec::new();
        for seg in rest.split("\n\n") {
            let s_trim = seg.trim();
            if s_trim.is_empty() {
                continue;
            }
            let (s_badges, s_rest) = split_leading_markers(s_trim);
            let badge_prefix = if s_badges.is_empty() {
                String::new()
            } else {
                s_badges
                    .into_iter()
                    .map(|b| format!(r#"<span class="p-badge">{}</span> "#, html_escape(&b)))
                    .collect::<String>()
            };
            parts_html.push(format!(
                r#"<div class="tc-line">{badge_prefix}<pre class="tc-pre tc-pre-inline">{}</pre></div>"#,
                format_prompt_html(s_rest)
            ));
        }
        let _ = write!(out, r#"<div class="tc-scroll">{}</div>"#, parts_html.join(""));
        return (out, expandable);
    }
    let _ = write!(
        out,
        r#"<pre class="tc-pre">{}</pre>"#,
        format_prompt_html(rest)
    );
    (out, expandable)
}

pub fn render_html(
    records: &[CallRecord],
    gap_s: f64,
    prices: Option<&Map<String, Value>>,
    title: &str,
    summary_opt: Option<&SummaryReport>,
) -> String {
    let owned_s;
    let s = match summary_opt {
        Some(su) => su,
        None => {
            owned_s = summarize(records, gap_s);
            &owned_s
        }
    };
    let total = s.input_total.max(1) as f64;
    let cache_pct = if s.input_total > 0 {
        crate::hardening::clamp_pct_0_100(s.cached_total as f64, total)
    } else {
        0.0
    };
    let mut fo = s.fan_out.clone();
    fo.sort_unstable();
    let med_fo = if fo.is_empty() { 0 } else { fo[fo.len() / 2] };
    let max_fo = fo.last().copied().unwrap_or(0);
    let cost_info = prices
        .filter(|_| !records.is_empty())
        .map(|pm| estimate_cost(records, pm));

    let mut stack_divs = Vec::new();
    let mut breakdown_rows = Vec::new();
    for kind in &s.kinds_order {
        let v = s.by_kind.get(kind).copied().unwrap_or(0);
        if v == 0 {
            continue;
        }
        let pct = crate::hardening::clamp_pct_0_100(v as f64, total);
        let col = kind_color_hex(kind);
        let label = html_escape(kind_label(kind));
        if pct > 0.0 {
            stack_divs.push(format!(
                r#"<div class="seg" style="width:{:.2}%;background:{col}" title="{label}: {} tokens ({pct:.1}%)"></div>"#,
                pct.max(0.5),
                fmt_num(v)
            ));
        }
        breakdown_rows.push(format!(
            r#"<tr><td><strong style="color:{col}">{label}</strong></td><td class="num dp-mono">{}</td><td class="num dp-mono">{pct:.1}%</td><td><div class="mini-track"><div class="mini-fill" style="width:{:.1}%;background:{col}"></div></div></td></tr>"#,
            fmt_num(v),
            pct.clamp(0.0, 100.0)
        ));
    }

    let mut session_rows = Vec::new();
    let mut session_options = Vec::new();
    for sess in &s.sessions {
        let sess_esc = html_escape(&sess.session);
        session_options.push(format!(r#"<option value="{sess_esc}">{sess_esc}</option>"#));
        let sess_cache_pct = if sess.input_total > 0 {
            100.0 * (sess.cached_total as f64) / (sess.input_total as f64)
        } else {
            0.0
        };
        let status_cls = if sess_cache_pct >= 50.0 {
            "dp-status-ready"
        } else if sess_cache_pct >= 15.0 {
            "dp-status-waiting"
        } else {
            "dp-status-unknown"
        };
        session_rows.push(format!(
            r#"<tr><td><strong>{sess_esc}</strong> <span class="dp-status {status_cls}">{sess_cache_pct:.0}% cached</span></td><td class="num dp-mono">{}</td><td class="num dp-mono">{}</td><td class="num dp-mono">{}</td><td class="num dp-mono">{}</td><td class="num dp-mono">{}</td><td class="num dp-mono">{}</td><td class="num dp-mono"><strong>{}</strong></td><td class="num dp-mono">{}</td><td class="num dp-mono">{}</td></tr>"#,
            fmt_usize(sess.turns_count),
            fmt_usize(sess.calls_count),
            fmt_num(sess.system),
            fmt_num(sess.history),
            fmt_num(sess.user_prompt),
            fmt_num(sess.tools_schema),
            fmt_num(sess.input_total),
            fmt_num(sess.cached_total),
            fmt_num(sess.output_total),
        ));
    }

    let max_turn_in = s
        .turns
        .iter()
        .map(|t| t.input_total.max(1))
        .max()
        .unwrap_or(1) as f64;
    let mut turn_rows = Vec::new();
    for t in &s.turns {
        let tag = format!("{} · Turn {}", t.session, t.turn);
        let t_tot = t.input_total.max(1) as f64;
        let t_cache_pct = if t.input_total > 0 {
            100.0 * (t.cached_total as f64) / t_tot
        } else {
            0.0
        };
        let t_sys_pct = 100.0 * (t.system as f64) / t_tot;
        let t_his_pct = 100.0 * (t.history as f64) / t_tot;
        let t_usr_pct = 100.0 * (t.user_prompt as f64) / t_tot;
        let t_tls_pct = 100.0 * (t.tools_schema as f64) / t_tot;

        let mut t_bars = Vec::new();
        for (k_name, kv, col) in [
            ("System Prompt", t.system, kind_color_hex("system")),
            (
                "Conversation History",
                t.history,
                kind_color_hex("history_user"),
            ),
            ("User Prompt", t.user_prompt, kind_color_hex("user_prompt")),
            ("Tools & Schema", t.tools_schema, kind_color_hex("tool_def")),
        ] {
            if kv > 0 {
                let w = 100.0 * (kv as f64) / max_turn_in;
                t_bars.push(format!(
                    r#"<span style="width:{w:.2}%;background:{col}" title="{k_name}: {} tok"></span>"#,
                    fmt_num(kv)
                ));
            }
        }
        let mut previews = Vec::new();
        if !t.user_text.is_empty() {
            let (body_html, expandable) = format_turn_card_body_html(&t.user_text);
            let exp_btn = if expandable {
                r#"<button type="button" class="dp-inline-btn tc-expand-btn" data-action="toggle-turn-card" aria-expanded="false">Expand</button>"#
            } else {
                ""
            };
            previews.push(format!(
                r#"<div class="turn-card"><div class="tc-head"><strong class="tc-kicker" style="color:{}">USER PROMPT</strong><span class="tc-head-right"><span class="tc-tok dp-mono">{} tok ({t_usr_pct:.0}%)</span>{exp_btn}</span></div>{body_html}</div>"#,
                kind_color_hex("user_prompt"),
                fmt_num(t.user_prompt),
            ));
        }
        if !t.history_text.is_empty() {
            let (body_html, expandable) = format_turn_card_body_html(&t.history_text);
            let exp_btn = if expandable {
                r#"<button type="button" class="dp-inline-btn tc-expand-btn" data-action="toggle-turn-card" aria-expanded="false">Expand</button>"#
            } else {
                ""
            };
            previews.push(format!(
                r#"<div class="turn-card"><div class="tc-head"><strong class="tc-kicker" style="color:{}">CONVERSATION HISTORY</strong><span class="tc-head-right"><span class="tc-tok dp-mono">{} tok ({t_his_pct:.0}%)</span>{exp_btn}</span></div>{body_html}</div>"#,
                kind_color_hex("history_user"),
                fmt_num(t.history),
            ));
        }
        if !t.response_text.is_empty() {
            let (body_html, expandable) = format_turn_card_body_html(&t.response_text);
            let exp_btn = if expandable {
                r#"<button type="button" class="dp-inline-btn tc-expand-btn" data-action="toggle-turn-card" aria-expanded="false">Expand</button>"#
            } else {
                ""
            };
            previews.push(format!(
                r#"<div class="turn-card"><div class="tc-head"><strong class="tc-kicker" style="color:#296e48">ASSISTANT OUTPUT</strong><span class="tc-head-right"><span class="tc-tok dp-mono">{} tok</span>{exp_btn}</span></div>{body_html}</div>"#,
                fmt_num(t.output_total),
            ));
        }
        let preview_row = if previews.is_empty() {
            String::new()
        } else {
            format!(
                r#"<tr class="turn-preview-row"><td colspan="10"><div class="turn-preview">{}</div></td></tr>"#,
                previews.join("")
            )
        };
        let cache_badge = if t.cached_total > 0 {
            format!(
                r#" <span class="dp-status dp-status-ready">{t_cache_pct:.0}%</span>"#
            )
        } else {
            String::new()
        };
        turn_rows.push(format!(
            r#"<tr class="turn-main-row"><td><span class="turn-pill">{}</span></td><td class="num dp-mono">{}</td><td class="num dp-mono"><strong>{}</strong> <span class="cell-pct">{t_sys_pct:.0}%</span></td><td class="num dp-mono"><strong>{}</strong> <span class="cell-pct">{t_his_pct:.0}%</span></td><td class="num dp-mono"><strong>{}</strong> <span class="cell-pct">{t_usr_pct:.0}%</span></td><td class="num dp-mono"><strong>{}</strong> <span class="cell-pct">{t_tls_pct:.0}%</span></td><td class="num dp-mono"><strong class="tot-num">{}</strong></td><td class="num dp-mono">{}{cache_badge}</td><td class="num dp-mono"><strong>{}</strong></td><td><div class="turn-bar">{}</div></td></tr>{preview_row}"#,
            html_escape(&tag),
            fmt_usize(t.calls_count),
            fmt_num(t.system),
            fmt_num(t.history),
            fmt_num(t.user_prompt),
            fmt_num(t.tools_schema),
            fmt_num(t.input_total),
            fmt_num(t.cached_total),
            fmt_num(t.output_total),
            t_bars.join("")
        ));
    }

    let max_in = s
        .call_details
        .iter()
        .map(|cd| cd.input_total.max(1))
        .max()
        .unwrap_or(1) as f64;
    let shown_cnt = s.call_details.len().min(150);

    // Build Edition Canvas nodes & SVG connector lines (Origin -> Turn 1 -> Turn 2 / Latest Call)
    let mut canvas_nodes = Vec::new();
    let mut canvas_svg = Vec::new();
    let sys_baseline = s.by_kind.get("system").copied().unwrap_or(0)
        + s.by_kind.get("tool_def").copied().unwrap_or(0);
    canvas_nodes.push(format!(
        r#"<button type="button" class="dp-edition-node" style="left:36px;top:128px" aria-pressed="true" data-action="jump-baseline">
          <span class="dp-edition-node-meta">BASELINE<span>↗</span></span>
          <strong>{}</strong>
          <span class="dp-edition-node-title">System + Tools tokens</span>
          <span class="dp-status dp-status-ready">First call: {} tok</span>
        </button>"#,
        fmt_num(sys_baseline),
        fmt_num(s.first_call_input)
    ));

    let turn_sample: Vec<_> = s.turns.iter().take(2).collect();
    if turn_sample.is_empty() {
        canvas_nodes.push(
            r#"<button type="button" class="dp-edition-node" style="left:286px;top:128px" disabled>
              <span class="dp-edition-node-meta">TURN<span>—</span></span>
              <strong>0</strong>
              <span class="dp-edition-node-title">No turns recorded</span>
              <span class="dp-status dp-status-unknown">Idle</span>
            </button>"#
                .to_string(),
        );
    } else {
        for (idx, t) in turn_sample.iter().enumerate() {
            let top_y = if turn_sample.len() == 1 {
                128
            } else if idx == 0 {
                48
            } else {
                210
            };
            let start_x = 36 + 184;
            let start_y = 128 + 62;
            let end_x = 286;
            let end_y = top_y + 62;
            let mid_x = (start_x + end_x) / 2;
            let is_cur = if idx == 0 { " class=\"is-current\"" } else { "" };
            canvas_svg.push(format!(
                r#"<g{is_cur}><path d="M {start_x} {start_y} C {mid_x} {start_y}, {mid_x} {end_y}, {end_x} {end_y}"/><circle cx="{start_x}" cy="{start_y}" r="3.5"/><path d="M {} {} L {end_x} {end_y} L {} {}"/></g>"#,
                end_x - 7,
                end_y - 4,
                end_x - 7,
                end_y + 4
            ));
            let st_cls = if t.cached_total > 0 {
                "dp-status-ready"
            } else {
                "dp-status-waiting"
            };
            canvas_nodes.push(format!(
                r#"<button type="button" class="dp-edition-node" style="left:286px;top:{top_y}px" data-action="jump-turns">
                  <span class="dp-edition-node-meta">{} · T{}<span>↗</span></span>
                  <strong>{}</strong>
                  <span class="dp-edition-node-title">Hist {} · User {} tok</span>
                  <span class="dp-status {st_cls}">{} call(s) · Out {}</span>
                </button>"#,
                html_escape(&t.session),
                t.turn,
                fmt_num(t.input_total),
                fmt_num(t.history),
                fmt_num(t.user_prompt),
                fmt_usize(t.calls_count),
                fmt_num(t.output_total)
            ));
        }
    }

    let call_sample: Vec<_> = s.call_details.iter().take(2).collect();
    for (idx, cd) in call_sample.iter().enumerate() {
        let top_y = if call_sample.len() == 1 {
            128
        } else if idx == 0 {
            48
        } else {
            210
        };
        let parent_y = if turn_sample.len() <= 1 {
            128 + 62
        } else if idx == 0 {
            48 + 62
        } else {
            210 + 62
        };
        let start_x = 286 + 184;
        let end_x = 546;
        let end_y = top_y + 62;
        let mid_x = (start_x + end_x) / 2;
        let is_cur = if idx == 0 { " class=\"is-current\"" } else { "" };
        canvas_svg.push(format!(
            r#"<g{is_cur}><path d="M {start_x} {parent_y} C {mid_x} {parent_y}, {mid_x} {end_y}, {end_x} {end_y}"/><circle cx="{start_x}" cy="{parent_y}" r="3.5"/><path d="M {} {} L {end_x} {end_y} L {} {}"/></g>"#,
            end_x - 7,
            end_y - 4,
            end_x - 7,
            end_y + 4
        ));
        let st_cls = if cd.cached > 0 {
            "dp-status-ready"
        } else {
            "dp-status-waiting"
        };
        canvas_nodes.push(format!(
            r#"<button type="button" class="dp-edition-node" style="left:546px;top:{top_y}px" data-action="open-dossier" data-call-idx="{}">
              <span class="dp-edition-node-meta">CALL #{}<span>↗</span></span>
              <strong>{}</strong>
              <span class="dp-edition-node-title">{}</span>
              <span class="dp-status {st_cls}">Cached {} · Out {}</span>
            </button>"#,
            cd.index,
            cd.index,
            fmt_num(cd.input_total),
            html_escape(&cd.model),
            fmt_num(cd.cached),
            fmt_num(cd.output)
        ));
    }

    let mut step_rows = Vec::new();
    for st in s.steps.iter().take(20) {
        let lbl = html_escape(
            st.label
                .as_deref()
                .or(st.model.as_deref())
                .unwrap_or("-"),
        );
        step_rows.push(format!(
            r#"<tr><td><code>{}</code></td><td>{lbl}</td><td class="num dp-mono">{}</td><td class="num dp-mono">{}</td><td class="num dp-mono">{}</td></tr>"#,
            html_escape(&st.step),
            fmt_usize(st.calls),
            fmt_num(st.input),
            fmt_num(st.fixed_per_call)
        ));
    }

    let mut ep_rows = Vec::new();
    for e in s.endpoints.iter().take(20) {
        let who = html_escape(&e.host.clone().unwrap_or_else(|| {
            if e.id.is_empty() {
                "-".to_string()
            } else {
                format!("#{}", e.id)
            }
        }));
        ep_rows.push(format!(
            r#"<tr><td><code>{who}</code></td><td><span class="dp-status dp-status-unknown">{}</span></td><td><code>{}</code></td><td class="num dp-mono">{}</td><td class="num dp-mono">{}</td></tr>"#,
            html_escape(&e.class),
            html_escape(&e.api),
            fmt_usize(e.calls),
            fmt_num(e.input)
        ));
    }

    let mut finding_cards = Vec::new();
    for f in &s.findings {
        let sev = html_escape(&f.severity);
        let status_cls = match f.severity.as_str() {
            "high" => "dp-status-held",
            "medium" => "dp-status-waiting",
            "low" => "dp-status-ready",
            _ => "dp-status-unknown",
        };
        let safe_href = if f.see.starts_with("https://") || f.see.starts_with("http://") {
            html_escape(&f.see)
        } else {
            "#".to_string()
        };
        finding_cards.push(format!(
            r#"<div class="finding sev-{sev}"><span class="dp-status {status_cls} badge badge-{sev}">{}</span><div class="finding-body"><div>{}</div><a href="{safe_href}" target="_blank" rel="noopener noreferrer">Troubleshooting guide &rarr;</a></div></div>"#,
            sev.to_ascii_uppercase(),
            html_escape(&f.text),
        ));
    }
    if finding_cards.is_empty() {
        finding_cards.push(
            r#"<div class="finding sev-info"><span class="dp-status dp-status-ready badge badge-info">OK</span><div class="finding-body">No token-waste anomalies triggered on this run.</div></div>"#
                .to_string(),
        );
    }

    let cost_card = cost_info
        .map(|ci| {
            format!(
                r#"<section class="dp-edition-paper card"><span class="dp-kicker k-label">07 / ESTIMATED COST</span><strong class="k-val">{:.4}</strong><span class="dp-edition-small k-sub">from configured price table</span></section>"#,
                ci.total
            )
        })
        .unwrap_or_default();

    let reasoning_card = if s.reasoning_total > 0 || s.cache_write_total > 0 {
        format!(
            r#"<section class="dp-edition-paper card"><span class="dp-kicker k-label">REASONING / CACHE WRITE</span><strong class="k-val">{}</strong><span class="dp-edition-small k-sub">cache write: {} tok</span></section>"#,
            fmt_num(s.reasoning_total),
            fmt_num(s.cache_write_total)
        )
    } else {
        String::new()
    };
    let html_lang = if crate::analyze::is_korean_locale() { "ko" } else { "en" };

    let title_esc = html_escape(title);
    let sess_cnt = fmt_usize(s.sessions.len());
    let turns_cnt = fmt_usize(s.turns.len());
    let calls_cnt = fmt_usize(s.calls);
    let in_tot = fmt_num(s.input_total);
    let med_in = fmt_num(s.median_input);
    let cached_tot = fmt_num(s.cached_total);
    let out_tot = fmt_num(s.output_total);
    let first_in = fmt_num(s.first_call_input);
    let stack_html = stack_divs.join("");
    let bd_html = breakdown_rows.join("");
    let sess_opts_html = session_options.join("");
    let sess_html = if session_rows.is_empty() {
        r#"<tr><td colspan="10" class="sub">No sessions recorded</td></tr>"#.to_string()
    } else {
        session_rows.join("")
    };
    let turn_html = if turn_rows.is_empty() {
        r#"<tr><td colspan="10" class="sub">No turns recorded</td></tr>"#.to_string()
    } else {
        turn_rows.join("")
    };
    let shown_calls = shown_cnt;
    let total_calls = s.call_details.len();
    let findings_html = finding_cards.join("");
    let findings_cnt = s.findings.len();
    let canvas_svg_html = canvas_svg.join("");
    let canvas_nodes_html = canvas_nodes.join("");
    let steps_html = if step_rows.is_empty() {
        r#"<tr><td colspan="5" class="sub">No steps recorded</td></tr>"#.to_string()
    } else {
        step_rows.join("")
    };
    let eps_html = if ep_rows.is_empty() {
        r#"<tr><td colspan="5" class="sub">No endpoints recorded</td></tr>"#.to_string()
    } else {
        ep_rows.join("")
    };

    let est_call_bytes = s
        .call_details
        .first()
        .map(|c| {
            c.prompts.system.len()
                + c.prompts.tools_schema.len()
                + c.prompts.user_prompt.len()
                + c.prompts.history.len()
                + c.prompts.response.len()
                + 1200
        })
        .unwrap_or(1200);
    let nonce_bytes: [u8; 16] = rand::random();
    let csp_nonce = hex::encode(nonce_bytes);
    let mut doc = String::with_capacity(24_576 + shown_cnt * est_call_bytes);
    let _ = write!(
        doc,
        r##"<!DOCTYPE html>
<html lang="{html_lang}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; script-src 'nonce-{csp_nonce}'; img-src data:; connect-src 'self';">
<title>{title_esc}</title>
<style>"##
    );
    let _ = write!(
        doc,
        r##"
:root {{
  --dp-bg: #f5f3ee;
  --dp-surface: #fffefa;
  --dp-ink: #202d35;
  --dp-muted: #56616a;
  --dp-rule: #cccac3;
  --dp-control: #7c858a;
  --dp-accent: #245e63;
  --dp-tint: #e5edeb;
  --dp-title: clamp(30px, 3.2vw, 44px);
  --dp-display: Georgia, "Noto Serif KR", "Times New Roman", serif;
  --cs-font: "Pretendard", -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Noto Sans KR", sans-serif;
  --cs-font-mono: "JetBrains Mono", ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
}}
"##
    );
    let _ = write!(
        doc,
        r##".dp-studio.dp-dark {{
  --dp-bg: #101c24;
  --dp-surface: #1b2b35;
  --dp-ink: #f4f2eb;
  --dp-muted: #bdc8ce;
  --dp-rule: #43535c;
  --dp-control: #8b9ba4;
  --dp-accent: #b9deda;
  --dp-tint: #30464e;
}}"##
    );
    let _ = write!(
        doc,
        r##"
*, *::before, *::after {{ box-sizing: border-box; }}
body {{ margin: 0; background: var(--dp-bg); color: var(--dp-ink); font: 14px/1.6 var(--cs-font); letter-spacing: 0; }}
.dp-studio {{ min-height: 100vh; background: var(--dp-bg); color: var(--dp-ink); }}
.dp-studio h1, .dp-studio h2, .dp-studio h3, .dp-studio p {{ margin: 0; }}"##
    );
    let _ = write!(
        doc,
        r##"
.dp-studio h1 {{ font: 400 var(--dp-title)/1.2 var(--dp-display); text-wrap: balance; }}
.dp-studio h2 {{ font: 400 24px/1.3 var(--dp-display); }}
.dp-studio h3 {{ font: 400 21px/1.3 var(--dp-display); }}
.dp-studio a {{ color: var(--dp-accent); text-underline-offset: 4px; }}
.dp-studio button, .dp-studio input, .dp-studio select {{ font: inherit; color: inherit; }}
.dp-studio button, .dp-studio select, .dp-studio input {{
  min-height: 38px; border: 1px solid var(--dp-control); border-radius: 6px;
  background: var(--dp-surface); padding: 6px 12px; max-width: 100%;
}}
.dp-studio button {{ cursor: pointer; transition: background 0.15s, border-color 0.15s, box-shadow 0.15s; }}
.dp-studio button:hover, .dp-studio button[aria-pressed="true"] {{ background: var(--dp-tint); }}
.dp-studio button[aria-pressed="true"] {{ border-color: var(--dp-accent); }}
.dp-studio :focus-visible {{ outline: 3px solid var(--dp-accent); outline-offset: 3px; }}
.dp-studio code, .dp-mono {{ font-family: var(--cs-font-mono); font-variant-numeric: tabular-nums; font-size: 12.5px; }}
.dp-masthead {{ padding: 12px 28px; display: flex; gap: 14px; align-items: center; justify-content: space-between; border-bottom: 1px solid var(--dp-rule); background: var(--dp-surface); flex-wrap: nowrap; }}
.dp-brand {{ display: flex; gap: 12px; align-items: center; text-decoration: none; color: var(--dp-ink) !important; font-size: 17px; font-weight: 650; white-space: nowrap; }}
.dp-brand-mark {{ width: 32px; height: 32px; border-radius: 6px; background: transparent; border: 1px solid var(--dp-accent); color: var(--dp-accent); display: inline-flex; align-items: center; justify-content: center; font: 400 18px/1 var(--dp-display); }}
.dp-brand small {{ display: block; font-size: 11.5px; font-weight: 400; color: var(--dp-muted); }}
.dp-switcher {{ display: flex; flex-wrap: wrap; gap: 4px; align-items: center; }}
.dp-switcher a {{ padding: 5px 10px; border: 1px solid transparent; border-radius: 6px; text-decoration: none; color: var(--dp-muted); font-size: 12.5px; white-space: nowrap; }}
.dp-switcher a:hover, .dp-switcher a[aria-current="page"] {{ border-color: var(--dp-control); color: var(--dp-ink); background: var(--dp-bg); }}
.dp-switcher a span {{ margin-right: 4px; font-family: var(--cs-font-mono); font-size: 10.5px; color: var(--dp-accent); }}
.dp-notice {{ padding: 8px 28px; display: flex; flex-wrap: wrap; gap: 6px 20px; border-bottom: 1px solid var(--dp-rule); color: var(--dp-muted); font-size: 12.5px; background: #faf8f3; }}
.dp-studio.dp-dark .dp-notice {{ background: #15242d; }}
.dp-notice strong {{ color: var(--dp-ink); font-weight: 600; letter-spacing: 0.04em; }}
.dp-page {{ padding: 32px 36px 72px; max-width: 1520px; margin: auto; }}
.dp-edition-lead {{ border-bottom: 1px solid var(--dp-rule); padding-bottom: 20px; margin-bottom: 26px; display: flex; justify-content: space-between; align-items: flex-end; gap: 18px; flex-wrap: wrap; }}
.dp-heading p, .sub {{ color: var(--dp-muted); margin-top: 6px; font-size: 13.5px; }}
.dp-kicker, .k-label {{ display: block; font-size: 10.5px; color: var(--dp-muted); margin-bottom: 5px; font-weight: 600; letter-spacing: 0.1em; text-transform: uppercase; font-family: var(--cs-font-mono); }}
.dp-edition-choice {{ display: grid; grid-template-columns: repeat(auto-fit, minmax(145px, 1fr)); gap: 14px; margin: 24px 0 36px; }}
.dp-edition-paper, .panel, .card {{ border: 1px solid var(--dp-rule); border-radius: 8px; padding: 16px 20px; background: var(--dp-surface); box-shadow: 0 4px 14px rgb(34 45 52 / 0.04); }}
.card .k-val {{ display: block; font: 400 24px/1.15 var(--dp-display); color: var(--dp-ink); margin-top: 4px; font-variant-numeric: tabular-nums; }}
.card .k-sub, .dp-edition-small {{ display: block; font-size: 11.5px; color: var(--dp-muted); margin-top: 6px; }}
.dp-edition-builder {{ border-bottom: 1px solid var(--dp-rule); margin: 28px 0 34px; padding-bottom: 12px; scroll-margin-top: 20px; }}
.dp-edition-builder > summary {{ display: flex; align-items: center; gap: 14px; padding: 16px 0; list-style: none; cursor: pointer; font-weight: 600; font-size: 16px; }}
.dp-edition-builder > summary::-webkit-details-marker {{ display: none; }}
.dp-edition-builder > summary::before {{ content: "+"; color: var(--dp-accent); font: 400 22px/1 var(--dp-display); }}
.dp-edition-builder[open] > summary::before {{ content: "\2212"; }}
.dp-edition-builder-body {{ padding: 14px 0 32px; }}
.dp-edition-info-grid {{ display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 24px; margin-top: 20px; }}
.dp-edition-facts {{ margin: 16px 0 22px; }}
.dp-edition-facts > div, .dp-dossier > div {{ display: flex; justify-content: space-between; gap: 16px; padding: 10px 0; border-bottom: 1px solid var(--dp-rule); font-size: 13px; }}
.dp-edition-facts dt, .dp-dossier dt {{ color: var(--dp-muted); }}
.dp-edition-facts dd, .dp-dossier dd {{ margin: 0; text-align: right; font-variant-numeric: tabular-nums; font-weight: 500; }}
.dp-edition-nav {{ display: flex; flex-wrap: wrap; gap: 8px; border-bottom: 1px solid var(--dp-rule); margin-top: 34px; }}
.dp-studio .dp-edition-nav button {{ border: 0; border-bottom: 2px solid transparent; border-radius: 0; background: transparent; padding: 10px 14px; color: var(--dp-muted); font-size: 13.5px; font-weight: 500; white-space: nowrap; }}
.dp-studio .dp-edition-nav button[aria-pressed="true"] {{ border-color: var(--dp-accent); color: var(--dp-ink); font-weight: 600; background: transparent; }}
.dp-edition-layout {{ margin-top: 32px; margin-bottom: 12px; }}
.dp-edition-canvas {{ background: #fcfbf7; border: 1px solid var(--dp-rule); border-radius: 8px; overflow: hidden; box-shadow: 0 16px 48px rgb(34 45 52 / 0.06); }}
.dp-studio.dp-dark .dp-edition-canvas {{ background: #16242d; }}
.dp-edition-canvas-head {{ display: flex; justify-content: space-between; align-items: flex-end; gap: 16px; padding: 20px 24px; flex-wrap: wrap; }}
.dp-edition-caption {{ color: var(--dp-muted); font-size: 12.5px; font-family: var(--cs-font-mono); }}
.dp-edition-scroll {{ max-width: 100%; overflow-x: auto; background: radial-gradient(circle at center, #dedbd2 0.75px, transparent 0.95px) 0 0 / 19px 19px, #f3f1ea; border-top: 1px solid #d6d3c9; }}
.dp-studio.dp-dark .dp-edition-scroll {{ background: radial-gradient(circle at center, #334650 0.75px, transparent 0.95px) 0 0 / 19px 19px, #132028; border-top-color: var(--dp-rule); }}
.dp-edition-map {{ position: relative; width: 790px; height: 368px; margin-inline: auto; }}
.dp-edition-map-labels {{ position: absolute; inset: 18px 0 auto; display: grid; grid-template-columns: 250px 260px 1fr; color: #647078; font: 600 11px/1.4 var(--cs-font-mono); letter-spacing: 0.1em; }}
.dp-edition-map-labels span {{ padding-left: 36px; }}
.dp-edition-lines {{ position: absolute; inset: 0; pointer-events: none; }}
.dp-edition-lines g {{ fill: none; stroke: #95a5a8; stroke-width: 1.7; stroke-linejoin: round; }}
.dp-edition-lines g.is-current {{ stroke: #245e63; stroke-width: 2.4; }}
.dp-edition-lines circle {{ fill: #f3f1ea; }}
.dp-studio button.dp-edition-node {{ position: absolute; display: flex; flex-direction: column; width: 184px; min-height: 126px; height: auto; padding: 10px 13px; gap: 4px; text-align: left; background: #fffefa; border: 1px solid #c5c8c0; border-radius: 7px; color: #202d35; box-shadow: 0 5px 16px rgb(27 43 50 / 0.09); }}
.dp-studio.dp-dark button.dp-edition-node {{ background: #1b2b35; color: #f4f2eb; border-color: #43535c; }}
.dp-studio button.dp-edition-node:hover, .dp-studio button.dp-edition-node[aria-pressed="true"] {{ border-color: #245e63; box-shadow: 0 9px 22px rgb(27 70 73 / 0.18); }}
.dp-edition-node-meta {{ display: flex; justify-content: space-between; width: 100%; color: #496069; font: 600 10px/1.3 var(--cs-font-mono); letter-spacing: 0.07em; }}
.dp-edition-node strong {{ font: 400 26px/1.1 var(--dp-display); }}
.dp-edition-node-title {{ font-size: 11px; color: #52616a; line-height: 1.3; white-space: normal; overflow-wrap: anywhere; max-width: 100%; }}
.dp-edition-node .dp-status {{ margin-top: auto; padding: 1px 6px; font-size: 10px; }}
.dp-status {{ display: inline-block; padding: 1px 7px; border: 1px solid var(--dp-rule); border-radius: 4px; font-size: 11px; font-weight: 600; width: fit-content; white-space: nowrap; background: transparent; }}
.dp-status-ready {{ color: #294c36; border-color: #a8c4ae; }}
.dp-status-waiting {{ color: #62471e; border-color: #cfb78c; }}
.dp-status-held {{ color: #793c3c; border-color: #d4a6a3; }}
.dp-status-unknown {{ color: #424d57; border-color: #b8c0c7; }}
.dp-edition-workspace {{ border-top: 1px solid var(--dp-rule); padding-top: 40px; margin-top: 44px; }}
.dp-edition-workspace > [data-area-sec] {{ margin-top: 56px; padding-top: 38px; border-top: 1px solid var(--dp-rule); scroll-margin-top: 20px; }}
.dp-edition-workspace > [data-area-sec]:first-of-type, .dp-edition-workspace.single-area > [data-area-sec] {{ margin-top: 0; padding-top: 0; border-top: 0; }}
.dp-edition-section-title {{ display: flex; justify-content: space-between; gap: 18px; align-items: baseline; margin: 0 0 20px; flex-wrap: wrap; }}
.dp-edition-section-title a {{ font-size: 12.5px; text-decoration: none; font-family: var(--cs-font-mono); }}
.stack-bar {{ display: flex; height: 24px; border-radius: 6px; overflow: hidden; background: #e7e4dc; border: 1px solid var(--dp-rule); margin-bottom: 18px; }}
.stack-bar .seg {{ height: 100%; transition: opacity 0.15s; }}
.stack-bar .seg:hover {{ opacity: 0.82; }}
.dp-table-wrap {{ overflow-x: auto; border: 1px solid var(--dp-rule); border-radius: 8px; background: var(--dp-surface); box-shadow: 0 4px 16px rgb(34 45 52 / 0.03); padding: 0; }}
.dp-table, table {{ width: 100%; border-collapse: collapse; text-align: left; font-size: 13px; }}
.dp-table th, table th {{ font-size: 11.5px; color: var(--dp-muted); font-weight: 600; background: var(--dp-bg); text-transform: uppercase; letter-spacing: 0.05em; font-family: var(--cs-font-mono); white-space: nowrap; }}
.dp-table td, .dp-table th, table td, table th {{ padding: 11px 12px; border-bottom: 1px solid var(--dp-rule); vertical-align: middle; }}
.dp-table tr:last-child td, table tr:last-child td {{ border-bottom: 0; }}
.dp-table tr.call-row:hover td {{ background: #faf8f2; }}
.dp-studio.dp-dark .dp-table tr.call-row:hover td {{ background: #213440; }}
td.num, th.num {{ text-align: right; font-variant-numeric: tabular-nums; white-space: nowrap; }}
.call-row td:nth-child(2) {{ white-space: nowrap; }}
.call-row .step-sub {{ display: block; font-size: 11px; color: var(--dp-muted); font-family: var(--cs-font); margin-top: 2px; max-width: 280px; white-space: normal; word-break: break-word; line-height: 1.35; }}
.dot {{ display: inline-block; width: 10px; height: 10px; border-radius: 3px; margin-right: 8px; vertical-align: middle; }}
.mini-track {{ width: 140px; height: 8px; background: #e7e4dc; border-radius: 4px; overflow: hidden; }}
.mini-fill {{ height: 100%; border-radius: 4px; }}
.call-actions {{ display: flex; align-items: center; gap: 8px; white-space: nowrap; }}
.call-bar {{ display: flex; height: 9px; width: 68px; flex-shrink: 0; background: #e7e4dc; border-radius: 4px; overflow: hidden; border: 1px solid #dcd9d0; }}
.call-bar span {{ display: block; height: 100%; }}
.dp-studio button.dp-inline-btn {{
  min-height: 26px; padding: 3px 9px; font-size: 11px; font-weight: 600;
  border: 1px solid var(--dp-rule); border-radius: 5px; background: var(--dp-bg); color: var(--dp-accent);
}}
.dp-studio button.dp-inline-btn:hover {{ background: var(--dp-tint); border-color: var(--dp-accent); }}
.turn-main-row td {{ background: var(--dp-surface); font-size: 13.5px; padding-block: 14px; }}
.turn-pill {{ display: inline-block; padding: 3px 10px; border-radius: 5px; background: transparent; color: var(--dp-accent); font: 700 12.5px/1.3 var(--cs-font-mono); border: 1px solid var(--dp-rule); white-space: nowrap; }}
.dp-studio.dp-dark .turn-pill {{ border-color: var(--dp-rule); }}
.cell-pct {{ display: inline-block; font-size: 11px; color: var(--dp-muted); font-weight: 500; margin-left: 2px; }}
.tot-num {{ font-size: 14px; color: var(--dp-ink); }}
.turn-bar {{ display: flex; height: 11px; width: 84px; background: #e7e4dc; border-radius: 4px; overflow: hidden; border: 1px solid #d5d2c8; }}
.turn-bar span {{ display: block; height: 100%; }}
.turn-preview-row td {{ background: #f7f5ef; padding: 16px 20px 26px; border-bottom: 1px solid var(--dp-rule); }}
.dp-studio.dp-dark .turn-preview-row td {{ background: #15242d; }}
.turn-preview {{ display: grid; grid-template-columns: repeat(auto-fit, minmax(340px, 1fr)); gap: 18px; align-items: start; }}
.turn-card {{ background: var(--dp-surface); border: 1px solid var(--dp-rule); border-radius: 8px; padding: 14px 18px; min-width: 0; }}
.tc-head {{ display: flex; justify-content: space-between; align-items: center; gap: 10px; margin-bottom: 10px; padding-bottom: 8px; border-bottom: 1px solid #edeae2; flex-wrap: wrap; }}
.tc-head-right {{ display: inline-flex; align-items: center; gap: 8px; }}
.dp-studio.dp-dark .tc-head {{ border-bottom-color: var(--dp-rule); }}
.tc-kicker {{ font: 700 11.5px/1.2 var(--cs-font-mono); letter-spacing: 0.06em; }}
.tc-tok {{ font-size: 11.5px; color: var(--dp-muted); font-weight: 500; }}
.tc-badges, .p-badges {{ display: flex; flex-wrap: wrap; gap: 6px; margin-bottom: 8px; }}
.p-badge {{ display: inline-block; padding: 1px 7px; border-radius: 4px; background: transparent; color: var(--dp-accent); font: 600 11px/1.4 var(--cs-font-mono); border: 1px solid var(--dp-rule); }}
.dp-studio.dp-dark .p-badge {{ border-color: var(--dp-rule); }}
.tc-text, .tc-line {{ font-size: 13px; color: var(--dp-ink); line-height: 1.6; margin-top: 6px; }}
.tc-line + .tc-line {{ margin-top: 10px; padding-top: 10px; border-top: 1px dashed var(--dp-rule); }}
.tc-pre {{ margin: 0; white-space: pre-wrap; word-break: break-word; overflow-wrap: anywhere; max-height: 280px; overflow-y: auto; font-size: 13px; line-height: 1.65; font-family: var(--cs-font); color: var(--dp-ink); padding-right: 4px; }}
.tc-pre-inline {{ max-height: none; overflow: visible; margin-top: 4px; }}
.tc-scroll {{ max-height: 280px; overflow-y: auto; padding-right: 4px; }}
.tc-kv-list {{ display: grid; gap: 7px; margin-top: 4px; max-height: 280px; overflow-y: auto; padding-right: 4px; }}
.tc-kv {{ display: flex; align-items: baseline; gap: 10px; font-size: 12.5px; line-height: 1.5; }}
.tc-k {{ font: 600 11.5px/1.3 var(--cs-font-mono); color: var(--dp-accent); min-width: 110px; flex-shrink: 0; }}
.tc-v {{ color: var(--dp-ink); white-space: pre-wrap; word-break: break-word; overflow-wrap: anywhere; min-width: 0; }}
.turn-card.is-expanded .tc-pre, .turn-card.is-expanded .tc-kv-list, .turn-card.is-expanded .tc-scroll {{ max-height: none; overflow-y: visible; }}
.call-detail-row td.call-detail-cell {{ background: #f7f5ef; padding: 16px 20px 22px; border-bottom: 1px solid var(--dp-rule); }}
.dp-studio.dp-dark .call-detail-row td.call-detail-cell {{ background: #15242d; }}
.p-box {{ display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 16px; width: 100%; align-items: start; }}
@media (max-width: 820px) {{ .p-box {{ grid-template-columns: 1fr; }} }}
.p-sec {{ border: 1px solid var(--dp-rule); border-radius: 8px; padding: 14px 16px; background: var(--dp-surface); min-width: 0; }}
.p-head {{ font-size: 12.5px; margin-bottom: 10px; display: flex; justify-content: space-between; align-items: center; gap: 8px; border-bottom: 1px solid #eceae2; padding-bottom: 8px; }}
.dp-studio.dp-dark .p-head {{ border-bottom-color: var(--dp-rule); }}
.p-pre {{ margin: 0; white-space: pre-wrap; word-break: break-word; max-height: 300px; overflow-y: auto; font-size: 12px; line-height: 1.6; font-family: var(--cs-font-mono); color: var(--dp-ink); }}
.j-key {{ color: #1c5a60; font-weight: 600; }}
.j-str {{ color: #25633f; }}
.j-num {{ color: #9c5614; font-weight: 600; }}
.j-kw {{ color: #684282; font-weight: 600; }}
.md-h {{ color: var(--dp-accent); font-weight: 700; }}
.dp-studio.dp-dark .j-key {{ color: #9ad4ce; }}
.dp-studio.dp-dark .j-str {{ color: #a5dfb8; }}
.dp-studio.dp-dark .j-num {{ color: #f2be7e; }}
.dp-studio.dp-dark .j-kw {{ color: #d3b2f0; }}
.finding {{ display: flex; align-items: flex-start; gap: 12px; padding: 14px 16px; border-radius: 7px; border: 1px solid var(--dp-rule); margin-bottom: 12px; background: var(--dp-bg); }}
.finding-body {{ font-size: 13px; line-height: 1.55; }}
.finding-body a {{ color: var(--dp-accent); font-size: 12px; font-weight: 600; display: inline-block; margin-top: 6px; }}
.dp-toolbar {{ display: flex; gap: 16px; align-items: flex-end; flex-wrap: wrap; margin-bottom: 18px; }}
.dp-toolbar label {{ display: grid; gap: 5px; font-size: 12.5px; color: var(--dp-muted); font-weight: 500; }}
.dp-toolbar input {{ width: 280px; }}
.dp-toolbar output {{ color: var(--dp-muted); font-size: 12.5px; padding: 8px 0; font-family: var(--cs-font-mono); }}
.dp-studio button.dp-edition-version {{
  min-height: 28px; padding: 2px 6px; border: 0; border-radius: 4px;
  background: transparent; color: var(--dp-accent); font: 600 13px/1.4 var(--cs-font-mono);
  font-variant-numeric: tabular-nums; text-decoration: underline; text-underline-offset: 3px;
}}
.dp-studio button.dp-edition-version:hover {{ background: var(--dp-tint); }}
.dp-edition-backdrop {{
  display: none; position: fixed; inset: 0; z-index: 999; background: rgb(20 37 44 / 0.34);
}}
.dp-edition-backdrop.is-open {{ display: block; }}
.dp-studio .dp-edition-drawer {{
  position: fixed; top: 0; right: 0; bottom: 0; margin: 0; padding: 0; width: min(640px, 100vw); max-width: 100vw;
  height: 100vh; border: 0; border-left: 1px solid var(--dp-rule);
  background: var(--dp-surface); color: var(--dp-ink); overflow-y: auto;
  box-shadow: -16px 0 48px rgb(20 37 44 / 0.18);
}}
.dp-edition-drawer-head {{
  position: sticky; top: 0; z-index: 2; background: var(--dp-surface);
  border-bottom: 1px solid var(--dp-rule); padding: 16px 24px;
  display: flex; align-items: center; justify-content: space-between; gap: 16px;
}}
.dp-edition-drawer-head span {{ font-weight: 600; font-size: 14px; }}
.dp-edition-dossier {{ padding: 24px; }}
.dp-edition-dossier h2 {{ font: 400 26px/1.3 var(--dp-display); margin: 8px 0 14px; }}
.dp-provenance {{ border-top: 1px solid var(--dp-rule); margin-top: 52px; padding-top: 16px; color: var(--dp-muted); font-size: 13px; }}
.dp-provenance summary {{ cursor: pointer; font-weight: 600; padding: 8px 0; }}
.dp-footer {{ display: flex; justify-content: space-between; flex-wrap: wrap; gap: 12px; margin: 0 36px; padding: 26px 0 44px; border-top: 1px solid var(--dp-rule); color: var(--dp-muted); font-size: 12.5px; }}
@media (max-width: 980px) {{
  .dp-masthead, .dp-notice, .dp-page {{ padding-inline: 20px; }}
  .dp-footer {{ margin-inline: 20px; }}
  .dp-edition-info-grid {{ grid-template-columns: 1fr; }}
}}
</style>
</head>
<body>
<div class="dp-studio dp-edition" id="tokprof-studio">
  <header class="dp-masthead">
    <a class="dp-brand" href="#preview-content">
      <span class="dp-brand-mark">T</span>
      <span>tokprof <small>Edition Dossier &middot; LLM Tokenomics</small></span>
    </a>
    <nav class="dp-switcher" aria-label="Quick section navigation">
      <a href="#edition-builder" aria-current="page"><span>01</span> Composition</a>
      <a href="#sec-sessions"><span>02</span> Sessions</a>
      <a href="#sec-turns"><span>03</span> Turns</a>
      <a href="#sec-calls"><span>04</span> Call Inspector</a>
      <a href="#sec-topology"><span>05</span> Topology &amp; Findings</a>
    </nav>
    <button type="button" data-action="toggle-theme" title="Toggle Edition Light / Dark paper theme">Paper / Night</button>
  </header>

  <div class="dp-notice">
    <strong>ZERO-CODE TELEMETRY &middot; EDITION REPORT</strong>
    <span>Sessions: {sess_cnt} &middot; Turns: {turns_cnt} &middot; Calls: {calls_cnt} &middot; Total Input: {in_tot} tok &middot; Cached: {cached_tot} ({cache_pct:.1}%) &middot; Output: {out_tot} tok</span>
  </div>

  <main id="preview-content" tabindex="-1">
    <div class="dp-page dp-edition">
      <div class="dp-edition-lead">
        <header class="dp-heading">
          <span class="dp-kicker">TOKPROF / EDITION DOSSIER</span>
          <h1>{title_esc}</h1>
          <p class="sub">Zero-code LLM input token decomposition &mdash; system prompt, conversation history, user prompt, and tools, carefully composed.</p>
        </header>
        <span class="dp-status dp-status-ready">{calls_cnt} calls profiled &middot; {cache_pct:.1}% cache hit</span>
      </div>

      <div class="dp-edition-choice cards" role="group" aria-label="Key token metrics">
        <section class="dp-edition-paper card"><span class="dp-kicker k-label">01 / SESSIONS &amp; TURNS</span><strong class="k-val">{sess_cnt} / {turns_cnt}</strong><span class="dp-edition-small k-sub">{calls_cnt} total LLM call(s)</span></section>
        <section class="dp-edition-paper card"><span class="dp-kicker k-label">02 / INPUT TOKENS</span><strong class="k-val">{in_tot}</strong><span class="dp-edition-small k-sub">median {med_in} / call</span></section>
        <section class="dp-edition-paper card"><span class="dp-kicker k-label">03 / CACHED INPUT</span><strong class="k-val">{cached_tot}</strong><span class="dp-edition-small k-sub">{cache_pct:.1}% cache hit rate</span></section>
        <section class="dp-edition-paper card"><span class="dp-kicker k-label">04 / OUTPUT TOKENS</span><strong class="k-val">{out_tot}</strong><span class="dp-edition-small k-sub">generated by model</span></section>
        <section class="dp-edition-paper card"><span class="dp-kicker k-label">05 / FIXED OVERHEAD</span><strong class="k-val">{first_in}</strong><span class="dp-edition-small k-sub">first call input</span></section>
        <section class="dp-edition-paper card"><span class="dp-kicker k-label">06 / FAN-OUT</span><strong class="k-val">{med_fo}</strong><span class="dp-edition-small k-sub">median calls/turn (max {max_fo})</span></section>
        {reasoning_card}
        {cost_card}
      </div>

      <details class="dp-edition-builder" id="edition-builder" open>
        <summary><span>1. Input Token Breakdown (Total) &amp; Diagnostic Dossier</span></summary>
        <div class="dp-edition-builder-body">
          <div class="stack-bar">{stack_html}</div>
          <div class="dp-edition-info-grid">
            <section class="dp-edition-paper panel">
              <span class="dp-kicker">01 / COMPOSITION</span>
              <h3>1. Input Token Breakdown (Total)</h3>
              <div class="dp-table-wrap" style="margin-top:12px">
                <table class="dp-table">
                  <thead><tr><th>Component</th><th class="num">Tokens</th><th class="num">Share</th><th>Distribution</th></tr></thead>
                  <tbody>{bd_html}</tbody>
                </table>
              </div>
            </section>
            <section class="dp-edition-paper panel">
              <span class="dp-kicker">DIAGNOSTIC DOSSIER / FACTS</span>
              <h3>Findings &amp; Recommendations ({findings_cnt})</h3>
              <dl class="dp-edition-facts">
                <div><dt>First-Call Fixed Overhead</dt><dd class="dp-mono">{first_in} tok</dd></div>
                <div><dt>Median Input per Call</dt><dd class="dp-mono">{med_in} tok</dd></div>
                <div><dt>Prompt Cache Efficiency</dt><dd class="dp-mono">{cache_pct:.1}% ({cached_tot} / {in_tot})</dd></div>
                <div><dt>Turn Fan-out (Median / Max)</dt><dd class="dp-mono">{med_fo} / {max_fo} calls</dd></div>
              </dl>
              {findings_html}
            </section>
          </div>
        </div>
      </details>

      <nav class="dp-edition-nav" id="edition-navigation" aria-label="Edition workspace views">
        <button type="button" data-area-btn="all" aria-pressed="true">All Dossiers</button>
        <button type="button" data-area-btn="sessions" aria-pressed="false">2. Per-Session Summary ({sess_cnt})</button>
        <button type="button" data-area-btn="turns" aria-pressed="false">3. Per-Turn Breakdown ({turns_cnt})</button>
        <button type="button" data-area-btn="calls" aria-pressed="false">4. Call Inspector ({shown_calls})</button>
        <button type="button" data-area-btn="topology" aria-pressed="false">5. Steps &amp; Endpoints</button>
      </nav>

      <div class="dp-edition-layout">
        <section class="dp-edition-canvas" aria-label="Token flow lineage canvas">
          <div class="dp-edition-canvas-head">
            <div>
              <span class="dp-kicker">EDITION LINEAGE / TOKEN FLOW</span>
              <h2>Baseline &rarr; Turn Progression &rarr; Call Execution</h2>
            </div>
            <span class="dp-edition-caption" role="status">{sess_cnt} session(s) &middot; {turns_cnt} turn(s) &middot; select a call node to open its dossier</span>
          </div>
          <div class="dp-edition-scroll" role="region" aria-label="Token lineage map" tabindex="0">
            <div class="dp-edition-map">
              <div class="dp-edition-map-labels" aria-hidden="true"><span>ORIGIN / 01</span><span>TURNS / 02</span><span>EXECUTION / 03</span></div>
              <svg class="dp-edition-lines" width="790" height="368" viewBox="0 0 790 368" aria-hidden="true">{canvas_svg_html}</svg>
              {canvas_nodes_html}
            </div>
          </div>
        </section>
      </div>

      <div id="call-dossier-backdrop" class="dp-edition-backdrop">
        <aside id="call-dossier-drawer" class="dp-edition-drawer" role="dialog" aria-modal="true" aria-labelledby="edition-drawer-title">
          <header class="dp-edition-drawer-head">
            <span id="edition-drawer-title">Call Dossier &middot; Prompt Inspector</span>
            <button class="dp-edition-drawer-close" type="button" data-action="close-dossier">Close</button>
          </header>
          <section class="dp-edition-dossier" id="call-dossier-body"></section>
        </aside>
      </div>

      <section class="dp-section dp-edition-workspace" id="edition-workspace" tabindex="-1">
        <div data-area-sec="sessions" id="sec-sessions">
          <header class="dp-edition-section-title">
            <div><span class="dp-kicker">02 / SESSION DOSSIER</span><h2>2. Per-Session Summary</h2></div>
            <a href="#edition-navigation">&uarr; Navigation</a>
          </header>
          <div class="dp-table-wrap panel">
            <table class="dp-table">
              <thead>
                <tr>
                  <th>Session</th><th class="num">Turns</th><th class="num">Calls</th>
                  <th class="num">System Prompt</th><th class="num">Conv History</th><th class="num">User Prompt</th><th class="num">Tools &amp; Schema</th>
                  <th class="num">Total Input</th><th class="num">Cached</th><th class="num">Output</th>
                </tr>
              </thead>
              <tbody>{sess_html}</tbody>
            </table>
          </div>
        </div>

        <div data-area-sec="turns" id="sec-turns">
          <header class="dp-edition-section-title">
            <div><span class="dp-kicker">03 / TURN LINEAGE</span><h2>3. Per-Turn Breakdown (System Prompt vs. Conversation History vs. User Prompt)</h2></div>
            <a href="#edition-navigation">&uarr; Navigation</a>
          </header>
          <div class="dp-table-wrap panel">
            <table class="dp-table">
              <thead>
                <tr>
                  <th>Turn</th><th class="num">Calls</th>
                  <th class="num">System</th><th class="num">History</th><th class="num">User</th><th class="num">Tools</th>
                  <th class="num">Input</th><th class="num">Cached</th><th class="num">Out</th><th>Composition</th>
                </tr>
              </thead>
              <tbody>{turn_html}</tbody>
            </table>
          </div>
        </div>

        <div data-area-sec="calls" id="sec-calls">
          <header class="dp-edition-section-title">
            <div><span class="dp-kicker">04 / CALL INSPECTOR</span><h2>4. Per-Call Timeline &amp; Full Prompt Inspector ({shown_calls} of {total_calls} call(s))</h2></div>
            <a href="#edition-navigation">&uarr; Navigation</a>
          </header>
          <div class="dp-toolbar">
            <label>Filter Calls<input type="search" id="call-search" placeholder="Model, turn, or prompt text..." /></label>
            <label>Session<select id="call-session-filter"><option value="all">All sessions</option>{sess_opts_html}</select></label>
            <output id="call-filter-count" aria-live="polite">{shown_calls} call(s) shown &middot; click #call to open Dossier Drawer</output>
          </div>
          <div class="dp-table-wrap panel">
            <table class="dp-table dp-edition-release-table" id="calls-table">
              <thead>
                <tr>
                  <th class="num">#</th><th>Turn</th><th>Model / Step</th>
                  <th class="num">System</th><th class="num">History</th><th class="num">User</th><th class="num">Tools</th>
                  <th class="num">Input</th><th class="num">Cached</th><th class="num">Out</th><th class="num">Time</th><th>Prompts &amp; Response</th>
                </tr>
              </thead>
              <tbody>"##
    );

    if shown_cnt == 0 {
        doc.push_str(r##"<tr><td colspan="12" class="sub">No calls recorded</td></tr>"##);
    } else {
        let mut sec_cache: HashMap<(&'static str, i64, u64, u64, usize), String> =
            HashMap::with_capacity(64);
        for cd in s.call_details.iter().take(150) {
            let sess_esc = html_escape(&cd.session);
            let model_esc = html_escape(&cd.model);
            let lat = cd
                .latency_ms
                .map(|ms| format!("{} ms", fmt_num(ms)))
                .unwrap_or_else(|| "-".to_string());
            let _ = write!(
                doc,
                r##"<tr class="call-row" data-call-idx="{idx}" data-session="{sess_esc}" data-turn="{sess_esc}·T{turn}" data-model="{model_esc}" data-input="{in_t}" data-cached="{ca_t}" data-output="{out_t}" data-system="{sys_t}" data-history="{his_t}" data-user="{usr_t}" data-tools="{tls_t}" data-latency="{lat}"><td class="num"><button type="button" class="dp-edition-version" data-action="open-dossier" data-call-idx="{idx}" title="Open Call #{idx} in Edition Dossier Drawer">#{idx}</button></td><td><code>{sess_esc}·T{turn}</code></td><td><code>{model_esc}</code>"##,
                idx = cd.index,
                turn = cd.turn,
                in_t = fmt_num(cd.input_total),
                ca_t = fmt_num(cd.cached),
                out_t = fmt_num(cd.output),
                sys_t = fmt_num(cd.system),
                his_t = fmt_num(cd.history),
                usr_t = fmt_num(cd.user_prompt),
                tls_t = fmt_num(cd.tools_schema),
            );
            if let Some(ref sl) = cd.step_label {
                if sl != &cd.model {
                    let _ = write!(
                        doc,
                        r##"<span class="step-sub" title="{0}">{0}</span>"##,
                        html_escape(sl)
                    );
                }
            }
            let _ = write!(
                doc,
                r##"</td><td class="num dp-mono">{}</td><td class="num dp-mono">{}</td><td class="num dp-mono">{}</td><td class="num dp-mono">{}</td><td class="num dp-mono"><strong>{}</strong></td><td class="num dp-mono">{}</td><td class="num dp-mono">{}</td><td class="num dp-mono">{lat}</td><td><div class="call-actions"><div class="call-bar">"##,
                fmt_num(cd.system),
                fmt_num(cd.history),
                fmt_num(cd.user_prompt),
                fmt_num(cd.tools_schema),
                fmt_num(cd.input_total),
                fmt_num(cd.cached),
                fmt_num(cd.output),
            );
            for (k_name, kv, col) in [
                ("System Prompt", cd.system, kind_color_hex("system")),
                (
                    "Conversation History",
                    cd.history,
                    kind_color_hex("history_user"),
                ),
                ("User Prompt", cd.user_prompt, kind_color_hex("user_prompt")),
                ("Tools & Schema", cd.tools_schema, kind_color_hex("tool_def")),
            ] {
                if kv > 0 {
                    let w = 100.0 * (kv as f64) / max_in;
                    let _ = write!(
                        doc,
                        r##"<span style="width:{w:.2}%;background:{col}" title="{k_name}: {} tok"></span>"##,
                        fmt_num(kv)
                    );
                }
            }
            doc.push_str("</div>");
            let p = &cd.prompts;
            let has_any_prompt = !p.system.is_empty()
                || !p.history.is_empty()
                || !p.user_prompt.is_empty()
                || !p.tools_schema.is_empty()
                || !p.other.is_empty()
                || !p.response.is_empty();
            if has_any_prompt {
                let btn_label = if cd.index == 1 {
                    "&#9662; Prompts"
                } else {
                    "&#9656; Prompts"
                };
                let _ = write!(
                    doc,
                    r##"<button type="button" class="dp-inline-btn" id="call-toggle-btn-{idx}" data-action="toggle-call-detail" data-call-idx="{idx}">{btn_label}</button><button type="button" class="dp-inline-btn" data-action="open-dossier" data-call-idx="{idx}" title="Open in right-side Dossier Drawer">Drawer &nearr;</button></div></td></tr>"##,
                    idx = cd.index
                );
                let disp = if cd.index == 1 { "" } else { r#" style="display:none""# };
                let _ = write!(
                    doc,
                    r##"<tr class="call-detail-row" id="call-detail-row-{idx}" data-parent-idx="{idx}"{disp}><td colspan="12" class="call-detail-cell"><div class="p-box" id="call-prompts-{idx}">"##,
                    idx = cd.index
                );
                for (val, label, tok_cnt, col) in [
                    (&p.system, "System Prompt", cd.system, kind_color_hex("system")),
                    (
                        &p.history,
                        "Conversation History",
                        cd.history,
                        kind_color_hex("history_user"),
                    ),
                    (
                        &p.user_prompt,
                        "Current User Prompt",
                        cd.user_prompt,
                        kind_color_hex("user_prompt"),
                    ),
                    (
                        &p.tools_schema,
                        "Tools & Response Schema",
                        cd.tools_schema,
                        kind_color_hex("tool_def"),
                    ),
                    (&p.other, "Other Context", cd.other, kind_color_hex("other")),
                    (&p.response, "Assistant Output", cd.output, "#296e48"),
                ] {
                    if !val.is_empty() {
                        let (h1, h2) = fast_hash_pair(val.as_bytes());
                        let ckey = (label, tok_cnt, h1, h2, val.len());
                        if let Some(cached_sec) = sec_cache.get(&ckey) {
                            doc.push_str(cached_sec);
                        } else {
                            let sec_html = format!(
                                r##"<div class="p-sec"><div class="p-head"><strong style="color:{col}">{label}</strong><span class="sub dp-mono">{} tokens</span></div><pre class="p-pre">{}</pre></div>"##,
                                fmt_num(tok_cnt),
                                format_prompt_html(val)
                            );
                            doc.push_str(&sec_html);
                            sec_cache.insert(ckey, sec_html);
                        }
                    }
                }
                doc.push_str("</div></td></tr>");
            } else {
                doc.push_str(
                    r##"<span class="sub">no text stored (re-capture to inspect full prompt text)</span></div></td></tr>"##,
                );
            }
        }
    }

    let _ = write!(
        doc,
        r##"</tbody>
            </table>
          </div>
        </div>

        <div data-area-sec="topology" id="sec-topology">
          <header class="dp-edition-section-title">
            <div><span class="dp-kicker">05 / TOPOLOGY &amp; ENDPOINTS</span><h2>Per-Step Token Map &amp; Detected Endpoints</h2></div>
            <a href="#edition-navigation">&uarr; Navigation</a>
          </header>
          <div class="dp-edition-info-grid">
            <section class="dp-edition-paper panel">
              <span class="dp-kicker">STEP SIGNATURES</span>
              <h3>Per-Step Token Map</h3>
              <div class="dp-table-wrap" style="margin-top:12px">
                <table class="dp-table">
                  <thead><tr><th>Step</th><th>Label / Model</th><th class="num">Calls</th><th class="num">Input</th><th class="num">Fixed/Call</th></tr></thead>
                  <tbody>{steps_html}</tbody>
                </table>
              </div>
            </section>
            <section class="dp-edition-paper panel">
              <span class="dp-kicker">ENDPOINT DISCOVERY</span>
              <h3>Detected Endpoints</h3>
              <div class="dp-table-wrap" style="margin-top:12px">
                <table class="dp-table">
                  <thead><tr><th>Host</th><th>Class</th><th>API</th><th class="num">Calls</th><th class="num">Input</th></tr></thead>
                  <tbody>{eps_html}</tbody>
                </table>
              </div>
            </section>
          </div>
        </div>

        <details class="dp-provenance">
          <summary>Provenance &amp; Measurement Methodology</summary>
          <p>Segment token counts are local tokenizer estimates (tiktoken BPE / heuristic); <strong>Unattributed</strong> is provider-reported input tokens minus counted segments (message framing, images, or hidden tokens). HTTP Authorization headers and API keys are never stored, and secrets matching token patterns are automatically redacted before writing.</p>
        </details>
      </section>
    </div>
  </main>

  <footer class="dp-footer">
    <span><strong>tokprof</strong> / Edition Diagnostic Dossier</span>
    <span>Zero-code LLM Token Profiler &middot; Local self-contained HTML artifact</span>
  </footer>
</div>
<script nonce="{csp_nonce}">
function showEditionArea(area) {{
  document.querySelectorAll('[data-area-btn]').forEach(function(btn) {{
    btn.setAttribute('aria-pressed', btn.getAttribute('data-area-btn') === area ? 'true' : 'false');
  }});
  var builder = document.getElementById('edition-builder');
  var canvas = document.querySelector('.dp-edition-layout');
  var cards = document.querySelector('.dp-edition-choice');
  if (builder) builder.style.display = (area === 'all') ? '' : 'none';
  if (canvas) canvas.style.display = (area === 'all') ? '' : 'none';
  if (cards) cards.style.display = (area === 'all') ? '' : 'none';
  document.querySelectorAll('[data-area-sec]').forEach(function(sec) {{
    sec.style.display = (area === 'all' || sec.getAttribute('data-area-sec') === area) ? '' : 'none';
  }});
  var ws = document.getElementById('edition-workspace');
  if (ws) ws.classList.toggle('single-area', area !== 'all');
}}
function toggleCallDetail(idx) {{
  var drow = document.getElementById('call-detail-row-' + idx);
  var btn = document.getElementById('call-toggle-btn-' + idx);
  if (!drow) return;
  var hidden = drow.style.display === 'none';
  drow.style.display = hidden ? '' : 'none';
  if (btn) btn.textContent = hidden ? '\u25BE Prompts' : '\u25B8 Prompts';
}}
function filterCalls() {{
  var q = (document.getElementById('call-search').value || '').toLowerCase().trim();
  var sess = document.getElementById('call-session-filter').value;
  var rows = document.querySelectorAll('#calls-table tbody tr.call-row');
  var shown = 0;
  rows.forEach(function(r) {{
    var idx = r.getAttribute('data-call-idx');
    var drow = document.getElementById('call-detail-row-' + idx);
    var dtext = drow ? drow.textContent.toLowerCase() : '';
    var okSess = (sess === 'all' || r.getAttribute('data-session') === sess);
    var okQ = (!q || r.textContent.toLowerCase().indexOf(q) !== -1 || dtext.indexOf(q) !== -1);
    var vis = okSess && okQ;
    r.style.display = vis ? '' : 'none';
    if (drow && !vis) drow.style.display = 'none';
    if (vis) shown++;
  }});
  var out = document.getElementById('call-filter-count');
  if (out) out.textContent = shown + ' call(s) shown · click ▾ View prompts or #call Drawer';
}}
function escHtml(str) {{
  return String(str || '').replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;').replace(/'/g, '&#39;');
}}
function openCallDossier(idx) {{
  var row = document.querySelector('tr.call-row[data-call-idx="' + idx + '"]');
  var backdrop = document.getElementById('call-dossier-backdrop');
  var body = document.getElementById('call-dossier-body');
  if (!row || !backdrop || !body) return;
  var promptsEl = document.getElementById('call-prompts-' + idx);
  var turnTxt = escHtml(row.getAttribute('data-turn'));
  var modelTxt = escHtml(row.getAttribute('data-model'));
  var inTxt = escHtml(row.getAttribute('data-input'));
  var caTxt = escHtml(row.getAttribute('data-cached'));
  var outTxt = escHtml(row.getAttribute('data-output'));
  var sysTxt = escHtml(row.getAttribute('data-system'));
  var hisTxt = escHtml(row.getAttribute('data-history'));
  var usrTxt = escHtml(row.getAttribute('data-user'));
  var tlsTxt = escHtml(row.getAttribute('data-tools'));
  var latTxt = escHtml(row.getAttribute('data-latency'));
  body.innerHTML =
    '<div class="dp-kicker">CALL DOSSIER / #' + Number(idx) + '</div>' +
    '<span class="dp-status dp-status-ready">' + turnTxt + '</span>' +
    '<h2>Call #' + Number(idx) + ' &middot; ' + modelTxt + '</h2>' +
    '<dl class="dp-dossier">' +
      '<div><dt>Session &middot; Turn</dt><dd class="dp-mono">' + turnTxt + '</dd></div>' +
      '<div><dt>Total Input / Cached / Output</dt><dd class="dp-mono">' + inTxt + ' / ' + caTxt + ' / ' + outTxt + ' tok</dd></div>' +
      '<div><dt>System / History / User / Tools</dt><dd class="dp-mono">' + sysTxt + ' / ' + hisTxt + ' / ' + usrTxt + ' / ' + tlsTxt + ' tok</dd></div>' +
      '<div><dt>Latency</dt><dd class="dp-mono">' + latTxt + '</dd></div>' +
    '</dl>';
  var pBox = document.createElement('div');
  pBox.className = 'p-box';
  pBox.style.gridTemplateColumns = '1fr';
  if (promptsEl) {{
    Array.from(promptsEl.childNodes).forEach(function(ch) {{ pBox.appendChild(ch.cloneNode(true)); }});
  }} else {{
    var pMsg = document.createElement('p');
    pMsg.className = 'sub';
    pMsg.textContent = 'No prompt text stored in this JSONL record (captured before prompt-text storage was enabled or with --no-content).';
    pBox.appendChild(pMsg);
  }}
  body.appendChild(pBox);
  backdrop.classList.add('is-open');
}}
function closeCallDossier() {{
  var backdrop = document.getElementById('call-dossier-backdrop');
  if (backdrop) backdrop.classList.remove('is-open');
}}
document.addEventListener('click', function(e) {{
  var bd = document.getElementById('call-dossier-backdrop');
  if (bd && e.target === bd) {{ closeCallDossier(); return; }}
  var areaBtn = e.target.closest ? e.target.closest('[data-area-btn]') : null;
  if (areaBtn) {{ showEditionArea(areaBtn.getAttribute('data-area-btn')); return; }}
  var actEl = e.target.closest ? e.target.closest('[data-action]') : null;
  if (!actEl) return;
  var act = actEl.getAttribute('data-action');
  if (act === 'toggle-theme') {{
    var st = document.getElementById('tokprof-studio');
    if (st) st.classList.toggle('dp-dark');
  }} else if (act === 'toggle-turn-card') {{
    var card = actEl.closest('.turn-card');
    if (card) {{
      var expanded = card.classList.toggle('is-expanded');
      actEl.setAttribute('aria-expanded', expanded ? 'true' : 'false');
      actEl.textContent = expanded ? 'Collapse' : 'Expand';
    }}
  }} else if (act === 'toggle-call-detail') {{
    toggleCallDetail(Number(actEl.getAttribute('data-call-idx')));
  }} else if (act === 'open-dossier') {{
    openCallDossier(Number(actEl.getAttribute('data-call-idx')));
  }} else if (act === 'close-dossier') {{
    closeCallDossier();
  }} else if (act === 'jump-baseline') {{
    showEditionArea('all');
    var b = document.getElementById('edition-builder');
    if (b) {{ b.open = true; b.scrollIntoView({{behavior: 'smooth'}}); }}
  }} else if (act === 'jump-turns') {{
    showEditionArea('turns');
    var t = document.getElementById('sec-turns');
    if (t) t.scrollIntoView({{behavior: 'smooth'}});
  }}
}});
var searchEl = document.getElementById('call-search');
if (searchEl) searchEl.addEventListener('input', filterCalls);
var sessEl = document.getElementById('call-session-filter');
if (sessEl) sessEl.addEventListener('change', filterCalls);
document.addEventListener('keydown', function(e) {{ if (e.key === 'Escape') closeCallDossier(); }});
(function() {{
  if (location.protocol !== 'http:' && location.protocol !== 'https:') return;
  var baseMtime = null;
  setInterval(function() {{
    fetch('/__tokprof/mtime', {{cache: 'no-store'}}).then(function(r) {{ return r.ok ? r.json() : null; }}).then(function(d) {{
      if (!d || !d.mtime_ms) return;
      if (baseMtime === null) {{ baseMtime = d.mtime_ms; }}
      else if (d.mtime_ms > baseMtime) {{ location.reload(); }}
    }}).catch(function() {{}});
  }}, 2500);
}})();
</script>
</body>
</html>
"##
    );
    doc
}
