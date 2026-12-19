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
/// `round(x[, digits])`, `min(a, ...)`, `max(a, ...)`, `abs(x)`,
/// `sqrt(x)`, `ln(x)`, `log10(x)`, `exp(x)`, `floor(x)`, and `ceil(x)`.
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
        "sqrt" => {
            if args.len() != 1 {
                return Err("sqrt(x) 仅接受 1 个参数".into());
            }
            let x = args[0];
            if x < 0.0 {
                return Err("sqrt(x) 定义域错误：参数不能为负数".into());
            }
            let out = x.sqrt();
            if !out.is_finite() {
                return Err("sqrt 结果溢出或为非有限数值".into());
            }
            Ok(out)
        }
        "ln" => {
            if args.len() != 1 {
                return Err("ln(x) 仅接受 1 个参数".into());
            }
            let x = args[0];
            if x <= 0.0 {
                return Err("ln(x) 定义域错误：参数必须大于 0".into());
            }
            let out = x.ln();
            if !out.is_finite() {
                return Err("ln 结果溢出或为非有限数值".into());
            }
            Ok(out)
        }
        "log10" => {
            if args.len() != 1 {
                return Err("log10(x) 仅接受 1 个参数".into());
            }
            let x = args[0];
            if x <= 0.0 {
                return Err("log10(x) 定义域错误：参数必须大于 0".into());
            }
            let out = x.log10();
            if !out.is_finite() {
                return Err("log10 结果溢出或为非有限数值".into());
            }
            Ok(out)
        }
        "exp" => {
            if args.len() != 1 {
                return Err("exp(x) 仅接受 1 个参数".into());
            }
            let out = args[0].exp();
            if !out.is_finite() {
                return Err("exp 结果溢出".into());
            }
            Ok(out)
        }
        "floor" => {
            if args.len() != 1 {
                return Err("floor(x) 仅接受 1 个参数".into());
            }
            let out = args[0].floor();
            if !out.is_finite() {
                return Err("floor 结果溢出或为非有限数值".into());
            }
            Ok(out)
        }
        "ceil" => {
            if args.len() != 1 {
                return Err("ceil(x) 仅接受 1 个参数".into());
            }
            let out = args[0].ceil();
            if !out.is_finite() {
                return Err("ceil 结果溢出或为非有限数值".into());
            }
            Ok(out)
        }
        other => Err(format!(
            "不支持的函数 '{other}'（支持 abs, min, max, round, sqrt, ln, log10, exp, floor, ceil）"
        )),
    }
}

pub struct CalcTool;

impl Tool for CalcTool {
    fn name(&self) -> &str {
        "calc"
    }

    fn description(&self) -> &str {
        "确定性算术求值器（支持四则运算、括号、幂、round/min/max/abs/sqrt/ln/log10/exp/floor/ceil），用于临床评分与剂量/百分比复核。"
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

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-10,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn math_functions_normal_cases() {
        assert_close(evaluate_calc_expression("sqrt(0)", None).unwrap().value, 0.0);
        assert_close(evaluate_calc_expression("sqrt(9)", None).unwrap().value, 3.0);
        assert_close(
            evaluate_calc_expression("SQRT(2)", None).unwrap().value,
            std::f64::consts::SQRT_2,
        );

        assert_close(evaluate_calc_expression("ln(1)", None).unwrap().value, 0.0);
        assert_close(
            evaluate_calc_expression("ln(exp(2.5))", None).unwrap().value,
            2.5,
        );

        assert_close(
            evaluate_calc_expression("log10(1)", None).unwrap().value,
            0.0,
        );
        assert_close(
            evaluate_calc_expression("LOG10(1000)", None).unwrap().value,
            3.0,
        );

        assert_close(evaluate_calc_expression("exp(0)", None).unwrap().value, 1.0);
        assert_close(
            evaluate_calc_expression("exp(1)", None).unwrap().value,
            std::f64::consts::E,
        );

        assert_close(
            evaluate_calc_expression("floor(2.9)", None).unwrap().value,
            2.0,
        );
        assert_close(
            evaluate_calc_expression("floor(-2.1)", None).unwrap().value,
            -3.0,
        );
        assert_close(
            evaluate_calc_expression("ceil(2.1)", None).unwrap().value,
            3.0,
        );
        assert_close(
            evaluate_calc_expression("ceil(-2.9)", None).unwrap().value,
            -2.0,
        );
    }

    #[test]
    fn meld_like_clinical_formula_using_ln() {
        let res = evaluate_calc_expression(
            "3.78 * ln(2.5) + 11.2 * ln(1.8) + 9.57 * ln(1.4) + 6.43",
            Some(2),
        )
        .unwrap();
        let expected =
            3.78 * 2.5f64.ln() + 11.2 * 1.8f64.ln() + 9.57 * 1.4f64.ln() + 6.43;
        let expected_rounded = (expected * 100.0).round() / 100.0;
        assert_close(res.value, expected_rounded);
        assert_eq!(res.formatted, format!("{expected_rounded:.2}"));
    }

    #[test]
    fn math_functions_domain_and_overflow_errors() {
        let err = evaluate_calc_expression("sqrt(-1)", None).unwrap_err();
        assert!(err.contains("定义域错误"), "unexpected err: {err}");

        let err = evaluate_calc_expression("ln(0)", None).unwrap_err();
        assert!(err.contains("定义域错误"), "unexpected err: {err}");

        let err = evaluate_calc_expression("ln(-2)", None).unwrap_err();
        assert!(err.contains("定义域错误"), "unexpected err: {err}");

        let err = evaluate_calc_expression("log10(0)", None).unwrap_err();
        assert!(err.contains("定义域错误"), "unexpected err: {err}");

        let err = evaluate_calc_expression("log10(-10)", None).unwrap_err();
        assert!(err.contains("定义域错误"), "unexpected err: {err}");

        let err = evaluate_calc_expression("exp(1000)", None).unwrap_err();
        assert!(err.contains("溢出"), "unexpected err: {err}");

        assert!(eval_builtin_fn("sqrt", &[f64::NAN]).is_err());
        assert!(eval_builtin_fn("ln", &[f64::NAN]).is_err());
        assert!(eval_builtin_fn("log10", &[f64::NAN]).is_err());
        assert!(eval_builtin_fn("exp", &[f64::INFINITY]).is_err());
        assert!(eval_builtin_fn("floor", &[f64::INFINITY]).is_err());
        assert!(eval_builtin_fn("ceil", &[f64::NEG_INFINITY]).is_err());
    }

    #[test]
    fn math_functions_wrong_arg_counts_and_unknown_fn_msg() {
        for fn_name in ["sqrt", "ln", "log10", "exp", "floor", "ceil"] {
            let zero_err = evaluate_calc_expression(&format!("{fn_name}()"), None).unwrap_err();
            assert!(
                zero_err.contains("仅接受 1 个参数"),
                "{fn_name}() err: {zero_err}"
            );
            let two_err =
                evaluate_calc_expression(&format!("{fn_name}(1, 2)"), None).unwrap_err();
            assert!(
                two_err.contains("仅接受 1 个参数"),
                "{fn_name}(1, 2) err: {two_err}"
            );
        }

        let unknown_err = evaluate_calc_expression("foo(1)", None).unwrap_err();
        for fn_name in ["sqrt", "ln", "log10", "exp", "floor", "ceil"] {
            assert!(
                unknown_err.contains(fn_name),
                "missing {fn_name} in unknown error: {unknown_err}"
            );
        }
    }
}
