use super::{Error, Result, Translations, fail};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::{Arc, LazyLock};

static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"^(?:[A-Za-z_$][\w$]*|\d+(?:\.\d+)?|===|!==|>>>|==|!=|=>|\+\+|--|&&|\|\||[+*/%<>=!&|^-]=|<<|>>|[\s\S])"
).unwrap()
});
static IDENTIFIER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_$][\w$]*$").unwrap());
static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+(?:\.\d+)?$").unwrap());
static E4X: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^<\s*(?:/?[A-Za-z!]|>)").unwrap());
static INCLUDE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#\s*include\b").unwrap());
static RESOURCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*(?:group|panel|dialog|palette)\s*\{").unwrap());

pub(crate) fn line_number(source: &str, position: usize) -> usize {
    source.as_bytes()[..position]
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count()
        + 1
}

pub(crate) struct Lines(Vec<usize>);

impl Lines {
    pub fn new(source: &str) -> Self {
        Self(
            source
                .bytes()
                .enumerate()
                .filter_map(|(index, byte)| (byte == b'\n').then_some(index))
                .collect(),
        )
    }

    pub fn number(&self, position: usize) -> usize {
        self.0.partition_point(|&line| line < position) + 1
    }
}

fn syntax_error(source: &str, position: usize, message: &str) -> Error {
    Error::Invalid(format!(
        "{message}（第 {} 行）",
        line_number(source, position)
    ))
}

#[derive(Debug, PartialEq, Eq)]
enum TokenKind {
    Code,
    String,
    Regex,
    ControlClose,
}

#[derive(Debug)]
struct Token {
    text: String,
    span: Range<usize>,
    kind: TokenKind,
}

impl Token {
    fn code(&self, value: &str) -> bool {
        self.kind != TokenKind::String && self.text == value
    }
}

#[derive(PartialEq, Eq)]
enum Slash {
    Regex,
    Division,
    Ambiguous,
}

fn slash_kind(tokens: &[Token]) -> Slash {
    let Some(previous) = tokens.last() else {
        return Slash::Regex;
    };
    if matches!(previous.kind, TokenKind::String | TokenKind::Regex) {
        return Slash::Division;
    }
    if previous.kind == TokenKind::ControlClose {
        return Slash::Regex;
    }
    let text = previous.text.as_str();
    if matches!(text, "}" | "break" | "continue" | "debugger")
        || tokens
            .iter()
            .rev()
            .nth(1)
            .is_some_and(|token| token.code("break") || token.code("continue"))
    {
        return Slash::Ambiguous;
    }
    if matches!(
        text,
        "return"
            | "throw"
            | "case"
            | "delete"
            | "void"
            | "typeof"
            | "new"
            | "in"
            | "instanceof"
            | "of"
            | "else"
            | "do"
            | "="
            | "("
            | "["
            | "{"
            | ","
            | ":"
            | ";"
            | "?"
            | "!"
            | "~"
            | "+"
            | "-"
            | "*"
            | "%"
            | "&"
            | "|"
            | "^"
            | "<"
            | ">"
            | "=="
            | "==="
            | "!="
            | "!=="
            | "&&"
            | "||"
            | "+="
            | "-="
            | "*="
            | "/="
            | "%="
            | "<="
            | ">="
            | "<<"
            | ">>"
            | ">>>"
    ) {
        Slash::Regex
    } else if matches!(text, ")" | "]" | "++" | "--")
        || IDENTIFIER.is_match(text)
        || NUMBER.is_match(text)
    {
        Slash::Division
    } else {
        Slash::Ambiguous
    }
}

fn regex_end(source: &str, start: usize) -> Result<usize> {
    let mut chars = source[start + 1..].char_indices().peekable();
    let mut in_class = false;
    while let Some((offset, c)) = chars.next() {
        match c {
            '\r' | '\n' | '\u{2028}' | '\u{2029}' => break,
            '\\' => {
                if !chars
                    .next()
                    .is_some_and(|(_, next)| !matches!(next, '\r' | '\n' | '\u{2028}' | '\u{2029}'))
                {
                    break;
                }
            }
            '[' => in_class = true,
            ']' => in_class = false,
            '/' if !in_class => {
                let begin = start + offset + 2;
                let mut flags = BTreeSet::new();
                let mut end = begin;
                while let Some((_, flag)) =
                    chars.next_if(|(_, c)| c.is_alphanumeric() || matches!(c, '_' | '$'))
                {
                    if !"gim".contains(flag) || !flags.insert(flag) {
                        return Err(syntax_error(
                            source,
                            begin,
                            "JSX 正则标志不支持或重复，未修改",
                        ));
                    }
                    end += flag.len_utf8();
                }
                return Ok(end);
            }
            _ => {}
        }
    }
    Err(syntax_error(source, start, "JSX 正则未闭合，未修改"))
}

pub(crate) fn unquote(raw: &str) -> Result<String> {
    let mut units = Vec::new();
    literal_units(raw, |unit, _| units.push(unit))?;
    String::from_utf16(&units).map_err(|_| Error::Invalid("字符串包含无效 Unicode 转义".into()))
}

fn literal_units(raw: &str, mut emit: impl FnMut(u16, Range<usize>)) -> Result<()> {
    let body = &raw[1..raw.len() - 1];
    let mut chars = body.char_indices().peekable();
    while let Some((begin, c)) = chars.next() {
        if c != '\\' {
            for &unit in c.encode_utf16(&mut [0; 2]).iter() {
                emit(unit, begin + 1..begin + c.len_utf8() + 1);
            }
            continue;
        }
        let escaped = match chars.next() {
            Some((_, c)) => c,
            None => return fail("字符串转义未闭合"),
        };
        let unit = match escaped {
            'u' | 'x' => {
                let count = if escaped == 'u' { 4 } else { 2 };
                let mut value = 0u16;
                for _ in 0..count {
                    let digit = chars
                        .next()
                        .and_then(|(_, c)| c.to_digit(16))
                        .ok_or_else(|| Error::Invalid("字符串十六进制转义无效".into()))?;
                    value = (value << 4) | (digit as u16);
                }
                value
            }
            'n' => b'\n'.into(),
            'r' => b'\r'.into(),
            't' => b'\t'.into(),
            'b' => 8,
            'f' => 12,
            'v' => 11,
            '0' if !chars.peek().is_some_and(|(_, c)| c.is_ascii_digit()) => 0,
            '0'..='9' => return fail("脚本包含不支持的旧式数字转义"),
            '\n' | '\u{2028}' | '\u{2029}' => continue,
            '\r' => {
                chars.next_if(|(_, c)| *c == '\n');
                continue;
            }
            other => {
                let end = chars.peek().map_or(body.len(), |(index, _)| *index);
                for &unit in other.encode_utf16(&mut [0; 2]).iter() {
                    emit(unit, begin + 1..end + 1);
                }
                continue;
            }
        };
        let end = chars.peek().map_or(body.len(), |(index, _)| *index);
        emit(unit, begin + 1..end + 1);
    }
    Ok(())
}
pub(crate) fn quote(value: &str, delimiter: char, ascii: bool) -> String {
    let mut result = String::new();
    result.push(delimiter);
    for c in value.chars() {
        match c {
            '\\' => result.push_str(r"\\"),
            '\r' => result.push_str(r"\r"),
            '\n' => result.push_str(r"\n"),
            '\t' => result.push_str(r"\t"),
            c if c == delimiter => {
                result.push('\\');
                result.push(c);
            }
            c if c.is_control() || (ascii && !c.is_ascii()) => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    use std::fmt::Write;
                    write!(result, "\\u{unit:04x}").expect("write to String");
                }
            }
            c => result.push(c),
        }
    }
    result.push(delimiter);
    result
}

fn string_end(source: &str, start: usize, delimiter: char) -> Result<usize> {
    let mut chars = source[start + delimiter.len_utf8()..]
        .char_indices()
        .peekable();
    while let Some((offset, c)) = chars.next() {
        match c {
            c if c == delimiter => return Ok(start + offset + delimiter.len_utf8() * 2),
            '\\' => {
                if chars.next().is_some_and(|(_, next)| next == '\r') {
                    chars.next_if(|(_, next)| *next == '\n');
                }
            }
            '\r' | '\n' | '\u{2028}' | '\u{2029}' => {
                return Err(syntax_error(source, start, "JSX 字符串格式不支持"));
            }
            _ => {}
        }
    }
    Err(syntax_error(source, start, "JSX 字符串未闭合"))
}

fn tokenize(source: &str) -> Result<Vec<Token>> {
    let mut result: Vec<Token> = Vec::new();
    let mut rest = source;
    let mut parens = Vec::new();
    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        if rest.is_empty() {
            break;
        }
        let start = source.len() - rest.len();
        let c = rest.chars().next().unwrap();
        if rest.starts_with("//") {
            rest = rest
                .find(['\n', '\r', '\u{2028}', '\u{2029}'])
                .map_or("", |end| &rest[end..]);
            continue;
        }
        if let Some(comment) = rest.strip_prefix("/*") {
            let end = comment
                .find("*/")
                .ok_or_else(|| syntax_error(source, start, "JSX 注释未闭合"))?;
            rest = &comment[end + 2..];
            continue;
        }
        if c == '#'
            && source[..start]
                .rsplit(['\n', '\r'])
                .next()
                .is_some_and(|line| line.trim().is_empty())
        {
            if INCLUDE.is_match(rest) {
                return Err(syntax_error(
                    source,
                    start,
                    "JSX 引用了外部代码，无法确认界面文字用途，未修改",
                ));
            }
            rest = rest.find(['\n', '\r']).map_or("", |end| &rest[end..]);
            continue;
        }
        if matches!(c, '"' | '\'') {
            let end = string_end(source, start, c)?;
            result.push(Token {
                text: unquote(&source[start..end])?,
                span: start..end,
                kind: TokenKind::String,
            });
            rest = &source[end..];
            continue;
        }
        if c == '/' {
            match slash_kind(&result) {
                Slash::Ambiguous => {
                    return Err(syntax_error(source, start, "JSX 斜杠上下文不明确，未修改"));
                }
                Slash::Regex => {
                    let end = regex_end(source, start)?;
                    result.push(Token {
                        text: "\0regex".into(),
                        span: start..end,
                        kind: TokenKind::Regex,
                    });
                    rest = &source[end..];
                    continue;
                }
                Slash::Division => {}
            }
        }
        if c == '\u{0060}'
            || (c == '<' && slash_kind(&result) != Slash::Division && E4X.is_match(rest))
        {
            return Err(syntax_error(
                source,
                start,
                "JSX 含模板或 E4X 等未支持语法，未修改",
            ));
        }
        let token = TOKENS.find(rest).unwrap().as_str();
        let end = start + token.len();
        let mut kind = TokenKind::Code;
        if token == "(" {
            let previous = result.last();
            let first = result.iter().rev().nth(1);
            let control = previous.is_some_and(|t| {
                t.kind == TokenKind::Code
                    && matches!(
                        t.text.as_str(),
                        "if" | "while" | "for" | "with" | "switch" | "catch"
                    )
            }) && !first.is_some_and(|t| t.code("."));
            let each =
                previous.is_some_and(|t| t.code("each")) && first.is_some_and(|t| t.code("for"));
            parens.push(control || each);
        } else if token == ")" && parens.pop() == Some(true) {
            kind = TokenKind::ControlClose;
        }
        result.push(Token {
            text: token.into(),
            span: start..end,
            kind,
        });
        rest = &source[end..];
    }
    Ok(result)
}

#[derive(Debug)]
pub(crate) struct Site {
    pub text: String,
    pub kind: &'static str,
    pub(super) span: Range<usize>,
    pub(super) outer: Option<(Range<usize>, Arc<str>)>,
    pub(super) control: Option<String>,
}

impl Site {
    pub fn start(&self) -> usize {
        self.outer
            .as_ref()
            .map_or(self.span.start, |(span, _)| span.start)
    }
}

struct Analysis<'a> {
    tokens: &'a [Token],
    pairs: BTreeMap<usize, usize>,
    usages: BTreeMap<&'a str, usize>,
    writes: BTreeMap<&'a str, usize>,
    bindings: BTreeMap<&'a str, Vec<usize>>,
    controls: BTreeSet<&'a str>,
    warnings: BTreeSet<&'static str>,
    sites: Vec<Site>,
}

impl<'a> Analysis<'a> {
    fn code(&self, index: usize, value: &str) -> bool {
        self.tokens
            .get(index)
            .is_some_and(|token| token.code(value))
    }

    fn name_before(&self, index: usize) -> Option<&'a str> {
        if index < 2 || !self.code(index - 1, "=") || (index >= 3 && self.code(index - 3, ".")) {
            return None;
        }
        let token = &self.tokens[index - 2];
        (token.kind == TokenKind::Code && self.writes.get(token.text.as_str()) == Some(&1))
            .then_some(token.text.as_str())
    }

    fn args(&self, open: usize, close: usize) -> Vec<Range<usize>> {
        let mut args = Vec::new();
        let mut start = open + 1;
        let mut index = start;
        while index < close {
            if let Some(end) = self.pairs.get(&index) {
                index = end + 1;
                continue;
            }
            if self.code(index, ",") {
                args.push(start..index);
                start = index + 1;
            }
            index += 1;
        }
        args.push(start..close);
        args
    }

    fn label(&mut self, range: Range<usize>, kind: &'static str, control: Option<&str>) {
        if range.len() == 1 {
            let mut token = &self.tokens[range.start];
            if token.kind != TokenKind::String
                && self.usages.get(token.text.as_str()) == Some(&2)
                && self.writes.get(token.text.as_str()) == Some(&1)
                && let Some(sites) = self.bindings.get(token.text.as_str())
                && sites.len() == 1
            {
                token = &self.tokens[sites[0]];
            }
            if token.kind == TokenKind::String {
                self.sites.push(Site {
                    text: token.text.clone(),
                    kind,
                    span: token.span.clone(),
                    outer: None,
                    control: control.map(str::to_owned),
                });
                return;
            }
        }
        self.warnings.insert("动态或复用的界面文案已跳过");
    }

    fn collect(&mut self) -> Result<()> {
        for (index, token) in self.tokens.iter().enumerate() {
            if self.code(index, "new")
                && self.code(index + 1, "Window")
                && let Some(&close) = self.pairs.get(&(index + 2))
                && self.code(index + 2, "(")
            {
                let name = self.name_before(index);
                self.controls.extend(name);
                let args = self.args(index + 2, close);
                if let Some(title) = args.get(1) {
                    self.label(title.clone(), "text", name);
                }
            }
            if index < 2
                || !self.code(index - 1, ".")
                || token.kind == TokenKind::String
                || self.tokens[index - 2].kind != TokenKind::Code
                || !self.controls.contains(self.tokens[index - 2].text.as_str())
            {
                continue;
            }
            if token.code("add")
                && self.code(index + 1, "(")
                && let Some(&close) = self.pairs.get(&(index + 1))
            {
                let args = self.args(index + 1, close);
                let name = self.name_before(index - 2);
                let arg = &args[0];
                if arg.len() != 1 || self.tokens[arg.start].kind != TokenKind::String {
                    self.warnings.insert("动态 ScriptUI 资源已跳过");
                    continue;
                }
                let resource = &self.tokens[arg.start];
                if matches!(
                    resource.text.to_ascii_lowercase().as_str(),
                    "button"
                        | "statictext"
                        | "panel"
                        | "group"
                        | "checkbox"
                        | "radiobutton"
                        | "dropdownlist"
                        | "listbox"
                        | "tabbedpanel"
                        | "tab"
                        | "item"
                ) {
                    self.controls.extend(name);
                    if let Some(label) = args.get(2) {
                        if self.code(label.start, "[")
                            && self.pairs.get(&label.start) == Some(&(label.end - 1))
                        {
                            for item in self.args(label.start, label.end - 1) {
                                self.label(item, "text", name);
                            }
                        } else {
                            self.label(label.clone(), "text", name);
                        }
                    }
                } else if RESOURCE.is_match(&resource.text) {
                    self.controls.extend(name);
                    let inner = tokenize(&resource.text)?;
                    let source: Arc<str> = Arc::from(resource.text.as_str());
                    for triple in inner.windows(3) {
                        let [property, colon, value] = triple else {
                            unreachable!()
                        };
                        if colon.code(":")
                            && value.kind == TokenKind::String
                            && (property.code("text") || property.code("helpTip"))
                        {
                            self.sites.push(Site {
                                text: value.text.clone(),
                                kind: if property.code("helpTip") {
                                    "tip"
                                } else {
                                    "text"
                                },
                                span: value.span.clone(),
                                outer: Some((resource.span.clone(), source.clone())),
                                control: name.map(str::to_owned),
                            });
                        }
                    }
                }
            }
            if (token.code("text") || token.code("helpTip")) && self.code(index + 1, "=") {
                let end = (index + 2..self.tokens.len())
                    .find(|&at| self.code(at, ";"))
                    .unwrap_or(self.tokens.len());
                let name = self.tokens[index - 2].text.as_str();
                self.label(
                    index + 2..end,
                    if token.code("helpTip") { "tip" } else { "text" },
                    Some(name),
                );
            }
        }
        Ok(())
    }

    fn filter(mut self) -> (Vec<Site>, Vec<String>) {
        let mut unsafe_controls = BTreeSet::new();
        for (index, token) in self.tokens.iter().enumerate() {
            if index >= 1
                && ((token.code("text") && self.code(index - 1, ".") && !self.code(index + 1, "="))
                    || (token.kind == TokenKind::String
                        && token.text == "text"
                        && self.code(index - 1, "[")))
                || (token.kind == TokenKind::Code
                    && self.controls.contains(token.text.as_str())
                    && !self.code(index + 1, ".")
                    && !self.code(index + 1, "="))
            {
                self.warnings
                    .insert("脚本读取界面文字或将控件传入未知逻辑，已跳过标签");
                return (
                    Vec::new(),
                    self.warnings.into_iter().map(str::to_owned).collect(),
                );
            }
            if self.controls.contains(token.text.as_str()) && token.kind == TokenKind::Code {
                let mut property = index + 1;
                while self.code(property, ".") {
                    if self.code(property + 1, "add") && self.code(property + 2, "=") {
                        unsafe_controls.insert(token.text.as_str());
                    }
                    property += 2;
                }
            }
        }
        let mut spans = BTreeSet::new();
        self.sites.retain(|site| {
            if site
                .control
                .as_deref()
                .is_some_and(|name| unsafe_controls.contains(name))
            {
                self.warnings.insert("界面控件方法被改写，已跳过该控件");
                return false;
            }
            site.text.bytes().any(|byte| byte.is_ascii_alphabetic())
                && spans.insert((site.start(), site.span.start, site.span.end))
        });
        (
            self.sites,
            self.warnings.into_iter().map(str::to_owned).collect(),
        )
    }
}

pub(crate) fn analyse(source: &str) -> Result<(Vec<Site>, Vec<String>)> {
    if source.contains('\0') {
        return fail("脚本含二进制字符，无法确认明文语法");
    }
    if source
        .trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
        .starts_with("@JSXBIN@")
    {
        return fail("JSXBIN 编码脚本不支持自动修改");
    }
    let tokens = tokenize(source)?;
    let mut analysis = Analysis {
        tokens: &tokens,
        pairs: BTreeMap::new(),
        usages: BTreeMap::new(),
        writes: BTreeMap::new(),
        bindings: BTreeMap::new(),
        controls: BTreeSet::new(),
        warnings: BTreeSet::new(),
        sites: Vec::new(),
    };
    let mut stack = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let value = token.text.as_str();
        if token.kind == TokenKind::String {
            if index >= 2
                && analysis.code(index - 1, "=")
                && (index + 1 == tokens.len()
                    || analysis.code(index + 1, ";")
                    || analysis.code(index + 1, ","))
            {
                let name = &tokens[index - 2];
                if name.kind == TokenKind::Code && IDENTIFIER.is_match(&name.text) {
                    analysis.bindings.entry(&name.text).or_default().push(index);
                }
            }
            continue;
        }
        if matches!(value, "eval" | "Function" | "evalFile") {
            return Err(syntax_error(
                source,
                token.span.start,
                "JSX 使用动态执行，无法确认界面文字用途，未修改",
            ));
        }
        *analysis.usages.entry(value).or_default() += 1;
        if IDENTIFIER.is_match(value)
            && analysis.code(index + 1, "=")
            && (index == 0 || !analysis.code(index - 1, "."))
        {
            *analysis.writes.entry(value).or_default() += 1;
        }
        match value {
            "(" | "[" | "{" => stack.push(index),
            ")" | "]" | "}" => {
                let opener = match value {
                    ")" => "(",
                    "]" => "[",
                    _ => "{",
                };
                let start = stack
                    .pop()
                    .filter(|&position| analysis.code(position, opener))
                    .ok_or_else(|| syntax_error(source, token.span.start, "JSX 括号不匹配"))?;
                analysis.pairs.insert(start, index);
            }
            _ => {}
        }
    }
    if let Some(&index) = stack.last() {
        return Err(syntax_error(
            source,
            tokens[index].span.start,
            "JSX 括号未闭合",
        ));
    }
    analysis.collect()?;
    Ok(analysis.filter())
}

pub(crate) fn apply(source: &str, sites: &[Site], translations: &Translations) -> Result<String> {
    let mut patches = BTreeMap::new();
    let mut resources = BTreeMap::new();
    let mut patch_bytes = 0usize;
    for site in sites {
        let Some(translation) = translations.get(&site.text) else {
            continue;
        };
        let positions = (site.span.start, site.span.end);
        if let Some((outer, value)) = &site.outer {
            let inner_delimiter = value.as_bytes()[site.span.start] as char;
            let outer_delimiter = source.as_bytes()[outer.start] as char;
            let resource = quote(translation, inner_delimiter, false);
            let encoded = quote(&resource, outer_delimiter, true);
            let replacement = encoded[1..encoded.len() - 1].to_owned();
            reserve_patch(&mut patch_bytes, replacement.len())?;
            let (_, inner): &mut (_, BTreeMap<_, _>) = resources
                .entry((outer.start, outer.end))
                .or_insert_with(|| (value.clone(), BTreeMap::new()));
            inner.insert(positions, replacement);
        } else {
            let delimiter = source.as_bytes()[site.span.start] as char;
            let replacement = quote(translation, delimiter, true);
            reserve_patch(&mut patch_bytes, replacement.len())?;
            patches.insert(positions, replacement);
        }
    }
    for ((start, end), (value, inner)) in resources {
        // The resource parser reports offsets in decoded text. Map those offsets back
        // to the outer source literal so existing escape sequences remain intact.
        let mut units = Vec::new();
        literal_units(&source[start..end], |_, span| units.push(span))?;
        let endpoints: BTreeSet<_> = inner.keys().flat_map(|&(a, b)| [a, b]).collect();
        let mut offsets = BTreeMap::new();
        let mut position = 0;
        for (index, c) in value.char_indices() {
            if endpoints.contains(&index) {
                offsets.insert(index, position);
            }
            position += c.len_utf16();
        }
        offsets.insert(value.len(), position);
        for ((a, b), replacement) in inner {
            let raw_start = units[offsets[&a]].start;
            let raw_end = units[offsets[&b] - 1].end;
            patches.insert((start + raw_start, start + raw_end), replacement);
        }
    }
    let result = patch_spans(source, patches)?;
    analyse(&result)?;
    Ok(result)
}

fn reserve_patch(total: &mut usize, bytes: usize) -> Result<()> {
    *total += bytes;
    if *total > super::MAX_FILE * 2 {
        return fail("汉化结果超过文件大小上限");
    }
    Ok(())
}
fn patch_spans(source: &str, patches: BTreeMap<(usize, usize), String>) -> Result<String> {
    let mut result = String::with_capacity(source.len());
    let mut last = 0;
    for ((start, end), replacement) in patches {
        if start < last {
            return fail("界面文本位置重叠，未写入脚本");
        }
        result.push_str(&source[last..start]);
        result.push_str(&replacement);
        last = end;
        if result.len() > super::MAX_FILE * 2 {
            return fail("汉化结果超过文件大小上限");
        }
    }
    result.push_str(&source[last..]);
    if result.len() > super::MAX_FILE * 2 {
        return fail("汉化结果超过文件大小上限");
    }
    Ok(result)
}
