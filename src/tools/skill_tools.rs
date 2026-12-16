use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{Tool, ToolAccess, ToolContext, ToolOutput};

#[derive(Debug, Deserialize)]
struct ReadSkillArgs {
    name: String,
}

/// Read-only tool for progressive disclosure of specialty or built-in `SKILL.md` instructions.
pub struct ReadSkillTool;

impl Tool for ReadSkillTool {
    fn name(&self) -> &'static str {
        "read_skill"
    }

    fn description(&self) -> &'static str {
        "按名称读取已加载专科或内置技能的完整指引正文（SKILL.md）。支持 <plugin>:<skill> 全限定名或全局唯一的短名称 <skill>。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "技能名称（推荐 <plugin>:<skill> 全限定名；全局唯一时也可传短名 <skill>）"
                }
            },
            "required": ["name"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let parsed: ReadSkillArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("read_skill 参数格式错误: {e}")),
            };
            let entry = match ctx.plugins.resolve_skill(&parsed.name) {
                Ok(entry) => entry,
                Err(e) => return ToolOutput::err(e.to_string()),
            };
            match entry.read_body() {
                Ok(body) => ToolOutput::ok_json(json!({
                    "qualified_name": entry.qualified_name,
                    "plugin_name": entry.plugin_name,
                    "skill_name": entry.skill_name,
                    "description": entry.description,
                    "body": body,
                })),
                Err(e) => ToolOutput::err(e.to_string()),
            }
        })
    }
}
