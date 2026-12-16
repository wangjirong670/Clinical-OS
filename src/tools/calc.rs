use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{Tool, ToolAccess, ToolContext, ToolOutput};

const MAX_EXPR_LEN: usize = 4096;
const MAX_DEPTH: usize = 64;

#[derive(Debug, Deserialize)]
struct CalcArgs {
    expression: String,
    #[serde(default)]
    precision: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CalcEvalResult {
    pub expression: String,
    pub value: f64,
    pub formatted: String,
}

/// Deterministic recursive-descent arithmetic evaluator.
///
/// Supports `+`, `-`, `*`, `/`, `^`/`**`, unary `+/-`, parentheses,
/// `round(x[, digits])`, `min(a, ...)`, `max(a, ...)`, and `abs(x)`.
pub fn evaluate_calc_expression(
    expression: &str,
    precision: Option<usize>,
) -> Result<CalcEvalResult, String> {
    let trimmed = expression.trim();
    if trimmed.is_empty() {
        return Err("算术表达式不能为空".into());
    }
    if trimmed.len() > MAX_EXPR_LEN {
        return Err(format!(
            "算术表达式长度超过上限（{} > {MAX_EXPR_LEN} 字节）",
            trimmed.len()
        ));
    }
    if let Some(p) = precision {
        if p > 12 {
            return Err(format!("precision={p} 超出允许范围（0..=12）"));
        }
    }

    let tokens = tokenize(trimmed)?;
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        depth: 0,
    };
    let raw_val = parser.parse_expr()?;
    if parser.pos != parser.tokens.len() {
        return Err(format!(
            "表达式存在未解析的尾部符号（位置 {}）",
            parser.pos
        ));
    }
    if !raw_val.is_finite() {
        return Err("计算结果溢出或为非有限数值（NaN/Inf）".into());
    }

    let value = match precision {
        Some(p) => {
            let factor = 10f64.powi(p as i32);
            let rounded = (raw_val * factor).round() / factor;
            if rounded == 0.0 {
                0.0
            } else {
                rounded
            }
        }
        None => {
            if raw_val == 0.0 {
                0.0
            } else {
                raw_val
            }
        }
    };

    let formatted = match precision {
        Some(p) => format!("{value:.p$}"),
        None => format_clean_float(value),
    };

    Ok(CalcEvalResult {
        expression: trimmed.to_string(),
        value,
        formatted,
    })
}

fn format_clean_float(v: f64) -> String {
    if (v - v.round()).abs() < 1e-12 && v.abs() < 1e15 {
        format!("{:.1}", v.round())
    } else {
        let s = format!("{v:.10}");
        let s = s.trim_end_matches('0').trim_end_matches('.');
        if s.contains('.') {
            s.to_string()
        } else {
            format!("{s}.0")
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Number(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Caret,
    LParen,
    RParen,
    Comma,
}

fn tokenize(input: &str) -> Result<Vec<Token>, String> {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut tokens = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'+' => {
                tokens.push(Token::Plus);
                i += 1;
            }
            b'-' => {
                tokens.push(Token::Minus);
                i += 1;
            }
            b'*' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    tokens.push(Token::Caret);
                    i += 2;
                } else {
                    tokens.push(Token::Star);
                    i += 1;
                }
            }
            b'/' => {
                tokens.push(Token::Slash);
                i += 1;
            }
            b'^' => {
                tokens.push(Token::Caret);
                i += 1;
            }
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            b'0'..=b'9' | b'.' => {
                let start = i;
                let mut seen_dot = b == b'.';
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'0'..=b'9' => i += 1,
                        b'.' if !seen_dot => {
                            seen_dot = true;
                            i += 1;
                        }
                        _ => break,
                    }
                }
                let num_str = &input[start..i];
                let num: f64 = num_str
                    .parse()
                    .map_err(|_| format!("非法数字字面量 '{num_str}'"))?;
                if !num.is_finite() {
                    return Err(format!("数字字面量溢出 '{num_str}'"));
                }
                tokens.push(Token::Number(num));
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push(Token::Ident(input[start..i].to_ascii_lowercase()));
            }
            _ => {
                let ch = input[i..].chars().next().unwrap_or('?');
                return Err(format!("表达式包含不支持的字符 '{ch}'"));
            }
        }
    }

    if tokens.is_empty() {
        return Err("算术表达式为空".into());
    }
    Ok(tokens)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).cloned();
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(format!("表达式嵌套深度超过上限（>{MAX_DEPTH}）"));
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_expr(&mut self) -> Result<f64, String> {
        self.enter()?;
        let mut lhs = self.parse_term()?;
        while let Some(tok) = self.peek() {
            match tok {
                Token::Plus => {
                    self.next();
                    let rhs = self.parse_term()?;
                    lhs += rhs;
                }
                Token::Minus => {
                    self.next();
                    let rhs = self.parse_term()?;
                    lhs -= rhs;
                }
                _ => break,
            }
            if !lhs.is_finite() {
                self.leave();
                return Err("加减运算结果溢出".into());
            }
        }
        self.leave();
        Ok(lhs)
    }

    fn parse_term(&mut self) -> Result<f64, String> {
        let mut lhs = self.parse_power()?;
        while let Some(tok) = self.peek() {
            match tok {
                Token::Star => {
                    self.next();
                    let rhs = self.parse_power()?;
                    lhs *= rhs;
                }
                Token::Slash => {
                    self.next();
                    let rhs = self.parse_power()?;
                    if rhs == 0.0 {
                        return Err("除数不能为零".into());
                    }
                    lhs /= rhs;
                }
                _ => break,
            }
            if !lhs.is_finite() {
                return Err("乘除运算结果溢出".into());
            }
        }
        Ok(lhs)
    }

    fn parse_power(&mut self) -> Result<f64, String> {
        let base = self.parse_unary()?;
        if matches!(self.peek(), Some(Token::Caret)) {
            self.next();
            let exp = self.parse_power()?;
            let res = base.powf(exp);
            if !res.is_finite() {
                return Err("幂运算结果溢出或无意义".into());
            }
            Ok(res)
        } else {
            Ok(base)
        }
    }

    fn parse_unary(&mut self) -> Result<f64, String> {
        match self.peek() {
            Some(Token::Plus) => {
                self.next();
                self.parse_unary()
            }
            Some(Token::Minus) => {
                self.next();
                let v = self.parse_unary()?;
                Ok(-v)
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<f64, String> {
        match self.next() {
            Some(Token::Number(n)) => Ok(n),
            Some(Token::LParen) => {
                let v = self.parse_expr()?;
                if !matches!(self.next(), Some(Token::RParen)) {
                    return Err("括号未闭合：缺少 ')'".into());
                }
                Ok(v)
            }
            Some(Token::Ident(name)) => {
                if !matches!(self.next(), Some(Token::LParen)) {
                    return Err(format!("未知标识符或缺少 '('：{name}"));
                }
                let mut args = Vec::new();
                if !matches!(self.peek(), Some(Token::RParen)) {
                    loop {
                        args.push(self.parse_expr()?);
                        match self.peek() {
                            Some(Token::Comma) => {
                                self.next();
                            }
                            Some(Token::RParen) => break,
                            _ => return Err(format!("函数 {name}(...) 参数语法错误")),
                        }
                    }
                }
                self.next(); // consume ')'
                eval_builtin_fn(&name, &args)
            }
            Some(other) => Err(format!("意外的语法符号：{other:?}")),
            None => Err("表达式意外结束".into()),
        }
    }
}

fn eval_builtin_fn(name: &str, args: &[f64]) -> Result<f64, String> {
    match name {
        "abs" => {
            if args.len() != 1 {
                return Err("abs(x) 仅接受 1 个参数".into());
            }
            Ok(args[0].abs())
        }
        "min" => {
            if args.is_empty() {
                return Err("min(...) 至少需要 1 个参数".into());
            }
            Ok(args.iter().copied().fold(f64::INFINITY, f64::min))
        }
        "max" => {
            if args.is_empty() {
                return Err("max(...) 至少需要 1 个参数".into());
            }
            Ok(args.iter().copied().fold(f64::NEG_INFINITY, f64::max))
        }
        "round" => match args.len() {
            1 => Ok(args[0].round()),
            2 => {
                let d = args[1];
                if !d.is_finite() || d < 0.0 || d > 12.0 || (d - d.round()).abs() > 1e-9 {
                    return Err("round(x, digits) 的 digits 必须为 0..=12 的整数".into());
                }
                let factor = 10f64.powi(d.round() as i32);
                let out = (args[0] * factor).round() / factor;
                if !out.is_finite() {
                    return Err("round 结果溢出".into());
                }
                Ok(out)
            }
            _ => Err("round 仅接受 1 或 2 个参数".into()),
        },
        other => Err(format!("不支持的函数 '{other}'（支持 abs, min, max, round）")),
    }
}

pub struct CalcTool;

impl Tool for CalcTool {
    fn name(&self) -> &'static str {
        "calc"
    }

    fn description(&self) -> &'static str {
        "确定性算术求值器（支持四则运算、括号、幂、round/min/max/abs），用于临床评分与剂量/百分比复核。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "expression": { "type": "string", "description": "纯算术表达式，如 '(3+4+2+2+1+3 - (2+2+1+1+1+2)) / (17 - 9) * 100'" },
                "precision": { "type": "integer", "minimum": 0, "maximum": 12, "description": "可选保留小数位数" }
            },
            "required": ["expression"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, _ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let parsed: CalcArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("calc 参数格式错误: {e}")),
            };

            let eval = match evaluate_calc_expression(&parsed.expression, parsed.precision) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("calc 计算失败: {e}")),
            };

            ToolOutput::ok_json(json!({
                "expression": eval.expression,
                "value": eval.value,
                "formatted": eval.formatted
            }))
        })
    }
}
