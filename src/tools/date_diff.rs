use chrono::{DateTime, Local, NaiveDate, Utc};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{Tool, ToolAccess, ToolContext, ToolOutput};

#[derive(Debug, Deserialize)]
struct DateDiffArgs {
    occurred_at: String,
    #[serde(default)]
    reference_date: Option<String>,
    #[serde(default)]
    window_days: Option<i64>,
    #[serde(default)]
    window_range: Option<[i64; 2]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DateDiffEvalResult {
    pub occurred_date: String,
    pub reference_date: String,
    pub elapsed_days: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub within_window: Option<bool>,
    pub status_label: String,
}

/// Parse either `YYYY-MM-DD` or RFC3339 timestamp into a Gregorian `NaiveDate`.
pub fn parse_gregorian_date(input: &str) -> Result<NaiveDate, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("日期不能为空".into());
    }
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return Ok(d);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.date_naive());
    }
    Err(format!(
        "日期 '{trimmed}' 格式非法，请使用 YYYY-MM-DD 或 RFC3339"
    ))
}

/// Deterministic Gregorian calendar day-difference and clinical window evaluation.
pub fn evaluate_date_diff(
    occurred_at: &str,
    reference_date: Option<&str>,
    window_days: Option<i64>,
    window_range: Option<[i64; 2]>,
) -> Result<DateDiffEvalResult, String> {
    let occ = parse_gregorian_date(occurred_at)?;
    let ref_d = match reference_date {
        Some(s) => parse_gregorian_date(s)?,
        None => Local::now().date_naive(),
    };
    let elapsed_days = (ref_d - occ).num_days();

    let (within_window, status_label) = if let Some([min_d, max_d]) = window_range {
        if min_d > max_d {
            return Err(format!(
                "window_range [{min_d}, {max_d}] 非法：最小值不能大于最大值"
            ));
        }
        let ok = elapsed_days >= min_d && elapsed_days <= max_d;
        let label = if ok {
            format!("在窗口 [{min_d}, {max_d}] 天内（已过 {elapsed_days} 天）")
        } else if elapsed_days < min_d {
            format!("未满窗口下限（已过 {elapsed_days} 天 < {min_d} 天）")
        } else {
            format!("已超过窗口上限（已过 {elapsed_days} 天 > {max_d} 天）")
        };
        (Some(ok), label)
    } else if let Some(days) = window_days {
        if days < 0 {
            return Err(format!("window_days ({days}) 不能为负数"));
        }
        let ok = elapsed_days >= 0 && elapsed_days <= days;
        let label = if ok {
            format!("在 {days} 天有效窗口内（已过 {elapsed_days} 天）")
        } else if elapsed_days < 0 {
            format!("发生日期晚于基准日（差值 {elapsed_days} 天）")
        } else {
            format!("已超出 {days} 天窗口（已过 {elapsed_days} 天）")
        };
        (Some(ok), label)
    } else {
        (None, format!("相距 {elapsed_days} 天"))
    };

    Ok(DateDiffEvalResult {
        occurred_date: occ.format("%Y-%m-%d").to_string(),
        reference_date: ref_d.format("%Y-%m-%d").to_string(),
        elapsed_days,
        within_window,
        status_label,
    })
}

pub struct DateDiffTool;

impl Tool for DateDiffTool {
    fn name(&self) -> &'static str {
        "date_diff"
    }

    fn description(&self) -> &'static str {
        "按公历确定性计算发生日期与基准日期的相距天数，并判定是否满足洗脱期/随访/化验时效窗口。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "occurred_at": { "type": "string", "description": "临床事件发生日期（YYYY-MM-DD 或 RFC3339）" },
                "reference_date": { "type": "string", "description": "可选基准日期（默认本机今日）" },
                "window_days": { "type": "integer", "minimum": 0, "description": "可选单上限窗口天数 [0, window_days]" },
                "window_range": {
                    "type": "array",
                    "items": { "type": "integer" },
                    "minItems": 2,
                    "maxItems": 2,
                    "description": "可选闭区间窗口 [min_days, max_days]，如洗脱期 [5, 7]"
                }
            },
            "required": ["occurred_at"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, _ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let parsed: DateDiffArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("date_diff 参数格式错误: {e}")),
            };

            let eval = match evaluate_date_diff(
                &parsed.occurred_at,
                parsed.reference_date.as_deref(),
                parsed.window_days,
                parsed.window_range,
            ) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("date_diff 计算失败: {e}")),
            };

            ToolOutput::ok_json(json!(eval))
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrentTimeArgs {}

pub struct CurrentTimeTool;

impl Tool for CurrentTimeTool {
    fn name(&self) -> &'static str {
        "current_time"
    }

    fn description(&self) -> &'static str {
        "只读返回当前时刻：本地日期（YYYY-MM-DD）、本地与 UTC 的 RFC3339 时间及英文星期名。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, _ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            if let Err(e) = serde_json::from_value::<CurrentTimeArgs>(args) {
                return ToolOutput::err(format!("current_time 参数格式错误: {e}"));
            }
            let utc_now = Utc::now();
            let local_now = utc_now.with_timezone(&Local);
            ToolOutput::ok_json(json!({
                "local_date": local_now.format("%Y-%m-%d").to_string(),
                "local_rfc3339": local_now.to_rfc3339(),
                "utc_rfc3339": utc_now.to_rfc3339(),
                "weekday": local_now.format("%A").to_string(),
            }))
        })
    }
}
