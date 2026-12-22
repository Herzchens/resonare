//! Cuts the player down to the functions a challenge runs.
//!
//! The player is some 3 MB of code, of which the signature and `n` challenges
//! run a few hundred functions out of some sixteen thousand. One evaluation
//! counts the calls of every `function` and `=>` body; a copy whose other
//! bodies throw instead then loads and solves with a fraction of the memory.
//! Nothing else changes, so the copy either computes what the player computes
//! or throws.

/// Called at the start of every counted body; one character for the same
/// reason as `MISSED`.
pub(super) const HIT: &str = "\u{266}";
/// Replaces a body that never ran; calling it throws. Some thirteen thousand
/// bodies are cut, so the name is one character the minified player, which
/// is ASCII, cannot use.
pub(super) const MISSED: &str = "\u{271}";

const REGEX_AFTER_WORD: &[&[u8]] = &[
    b"return",
    b"typeof",
    b"case",
    b"in",
    b"of",
    b"new",
    b"delete",
    b"void",
    b"throw",
    b"else",
    b"do",
    b"instanceof",
    b"yield",
    b"await",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Last {
    Start,
    /// An identifier or keyword, its start and end.
    Word(usize, usize),
    Value,
    /// A punctuator: `)`, `]` and `}` end a value, others do not.
    Punct(u8),
    /// The `)` after the condition of an `if` or a loop.
    Condition,
}

fn ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// The `{` and `}` offsets of every `function (..) {` and `=> {` body, in
/// source order, or `None` where the source does not scan for certain.
pub(super) fn function_bodies(source: &str) -> Option<Vec<(usize, usize)>> {
    let s = source.as_bytes();
    let mut i = 0;
    let mut last = Last::Start;
    // Braces open, each flagged when it opens a counted body.
    let mut braces: Vec<bool> = Vec::new();
    // Brace depths at which a template `${` was opened.
    let mut templates: Vec<usize> = Vec::new();
    // After `function`: the depth of its parameter list once inside it.
    let mut function_parens: Option<usize> = None;
    // Parentheses open, each flagged when it holds a condition.
    let mut parens: Vec<bool> = Vec::new();
    let mut bodies = Vec::new();
    let mut open_at: Vec<usize> = Vec::new();
    while i < s.len() {
        let b = s[i];
        match b {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'/' if s.get(i + 1) == Some(&b'/') => {
                i = s[i..]
                    .iter()
                    .position(|&c| c == b'\n')
                    .map_or(s.len(), |p| i + p);
            }
            b'/' if s.get(i + 1) == Some(&b'*') => {
                i += 2 + source[i + 2..].find("*/")? + 2;
            }
            b'\'' | b'"' => {
                i = skip_string(s, i)?;
                last = Last::Value;
            }
            b'`' => {
                i = skip_template(s, i + 1, &mut templates, braces.len())?;
                last = Last::Value;
            }
            b'}' if templates.last() == Some(&braces.len()) => {
                templates.pop();
                i = skip_template(s, i + 1, &mut templates, braces.len())?;
                last = Last::Value;
            }
            // After a block it starts a regex, after an object it divides.
            b'/' if last == Last::Punct(b'}') => return None,
            b'/' if regex_allowed(s, last) => {
                i = skip_regex(s, i)?;
                last = Last::Value;
            }
            b'{' => {
                let body = matches!(last, Last::Punct(b')'))
                    && function_parens == Some(parens.len())
                    || arrow_before(s, i);
                if body {
                    function_parens = None;
                    open_at.push(i);
                }
                braces.push(body);
                last = Last::Punct(b'{');
                i += 1;
            }
            b'}' => {
                if braces.pop()? {
                    bodies.push((open_at.pop()?, i));
                }
                last = Last::Punct(b'}');
                i += 1;
            }
            b'(' => {
                parens.push(matches!(last, Last::Word(start, end)
                    if matches!(&s[start..end], b"if" | b"while" | b"for" | b"with")));
                last = Last::Punct(b'(');
                i += 1;
            }
            b')' => {
                last = match parens.pop()? {
                    true => Last::Condition,
                    false => Last::Punct(b')'),
                };
                i += 1;
            }
            _ if ident_byte(b) && !b.is_ascii_digit() => {
                let start = i;
                while i < s.len() && ident_byte(s[i]) {
                    i += 1;
                }
                // The name of a property is no keyword.
                let property = last == Last::Punct(b'.') && !s[..start].ends_with(b"...");
                if &s[start..i] == b"function" && !property {
                    function_parens = Some(parens.len());
                }
                last = match property {
                    true => Last::Value,
                    false => Last::Word(start, i),
                };
            }
            _ if b.is_ascii_digit()
                || b == b'.' && s.get(i + 1).is_some_and(u8::is_ascii_digit) =>
            {
                i += 1;
                while i < s.len() && (ident_byte(s[i]) || s[i] == b'.') {
                    // An exponent sign belongs to the number.
                    if matches!(s[i], b'e' | b'E')
                        && matches!(s.get(i + 1), Some(b'+' | b'-'))
                        && !s[..i].ends_with(b"0x")
                    {
                        i += 1;
                    }
                    i += 1;
                }
                last = Last::Value;
            }
            // What follows `++` and `--` is an operand or divides one.
            b'+' | b'-' if s.get(i + 1) == Some(&b) => {
                last = Last::Value;
                i += 2;
            }
            _ => {
                last = Last::Punct(b);
                i += 1;
            }
        }
    }
    (braces.is_empty() && templates.is_empty() && parens.is_empty()).then_some(())?;
    bodies.sort_unstable();
    Some(bodies)
}

fn arrow_before(s: &[u8], at: usize) -> bool {
    let before = s[..at].trim_ascii_end();
    before.ends_with(b"=>")
}

fn regex_allowed(s: &[u8], last: Last) -> bool {
    match last {
        Last::Start | Last::Condition => true,
        Last::Value => false,
        Last::Punct(p) => !matches!(p, b')' | b']'),
        Last::Word(start, end) => REGEX_AFTER_WORD.contains(&&s[start..end]),
    }
}

fn skip_string(s: &[u8], from: usize) -> Option<usize> {
    let quote = s[from];
    let mut i = from + 1;
    loop {
        match *s.get(i)? {
            b'\\' => i += 2,
            b'\n' => return None,
            c if c == quote => return Some(i + 1),
            _ => i += 1,
        }
    }
}

/// Skips template text up to its end or to a `${`, which it records.
fn skip_template(s: &[u8], from: usize, templates: &mut Vec<usize>, depth: usize) -> Option<usize> {
    let mut i = from;
    loop {
        match *s.get(i)? {
            b'\\' => i += 2,
            b'`' => return Some(i + 1),
            b'$' if s.get(i + 1) == Some(&b'{') => {
                templates.push(depth);
                return Some(i + 2);
            }
            _ => i += 1,
        }
    }
}

fn skip_regex(s: &[u8], from: usize) -> Option<usize> {
    let mut i = from + 1;
    let mut class = false;
    loop {
        match *s.get(i)? {
            b'\\' => i += 2,
            b'\n' => return None,
            b'[' => {
                class = true;
                i += 1;
            }
            b']' => {
                class = false;
                i += 1;
            }
            b'/' if !class => break,
            _ => i += 1,
        }
    }
    i += 1;
    while i < s.len() && ident_byte(s[i]) {
        i += 1;
    }
    Some(i)
}

/// Where the first statement after the directives of the body opened at `open`
/// starts: `'use strict'` is one only with nothing before it. `None` where
/// that takes more than this to tell.
fn after_directives(source: &str, open: usize) -> Option<usize> {
    let s = source.as_bytes();
    let mut at = open + 1;
    loop {
        let start = skip_space(source, at)?;
        if !matches!(s.get(start)?, b'\'' | b'"') {
            return Some(at);
        }
        let end = skip_string(s, start)?;
        let next = skip_space(source, end)?;
        match s.get(next)? {
            b';' => at = next + 1,
            // All there is to the body, so it has nothing to apply to.
            b'}' => return Some(at),
            // A line break may end the statement or not.
            _ if source[end..next].contains('\n') => return None,
            // The start of an expression.
            _ => return Some(at),
        }
    }
}

/// The offset of what follows blanks and comments.
fn skip_space(source: &str, mut at: usize) -> Option<usize> {
    loop {
        let rest = source[at..].trim_start();
        at = source.len() - rest.len();
        if rest.starts_with("//") {
            at += rest.find('\n')?;
        } else if rest.starts_with("/*") {
            at += rest.find("*/")? + 2;
        } else {
            return Some(at);
        }
    }
}

/// The player with a counting call at the start of every body, or `None` if
/// the call could change what a body does.
pub(super) fn instrument(source: &str, bodies: &[(usize, usize)]) -> Option<String> {
    let mut out = String::with_capacity(source.len() + bodies.len() * 24);
    let mut last = 0;
    for (index, &(open, _)) in bodies.iter().enumerate() {
        let at = after_directives(source, open)?;
        out.push_str(&source[last..at]);
        out.push_str(HIT);
        out.push('(');
        out.push_str(&index.to_string());
        out.push_str(");");
        last = at;
    }
    out.push_str(&source[last..]);
    Some(out)
}

/// The player with every body that never ran replaced by a throwing call.
pub(super) fn cut(source: &str, bodies: &[(usize, usize)], ran: &[bool]) -> String {
    let mut out = String::new();
    let mut last = 0;
    for (index, &(open, close)) in bodies.iter().enumerate() {
        // Bodies inside one already cut are gone with it.
        if open < last || ran.get(index).copied().unwrap_or(false) {
            continue;
        }
        out.push_str(&source[last..=open]);
        out.push_str(MISSED);
        out.push_str("()");
        last = close;
    }
    out.push_str(&source[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bodies_text(source: &str) -> Vec<&str> {
        function_bodies(source)
            .unwrap()
            .into_iter()
            .map(|(open, close)| &source[open + 1..close])
            .collect()
    }

    #[test]
    fn finds_function_and_arrow_bodies_only() {
        let source = "var a=function(x,y={k:1}){if(x){return {v:x}}};b=(z)=>{return z};\
                      function c(){var o={f:function(){}}}class D{m(){}}";
        assert_eq!(
            bodies_text(source),
            [
                "if(x){return {v:x}}",
                "return z",
                "var o={f:function(){}}",
                "",
            ]
        );
    }

    #[test]
    fn braces_in_strings_comments_templates_and_regexes_are_skipped() {
        let source = "f=function(){var s='}{',t=\"{\";/* } */// }\n\
                      var r=/[}/]{2}/g,u=`a${function(){return '}'}()}b{`;return s+t+r+u}";
        let bodies = bodies_text(source);
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].ends_with("return s+t+r+u"));
        assert_eq!(bodies[1], "return '}'");
    }

    #[test]
    fn division_is_not_a_regex() {
        let source = "f=function(a){return a[0]/2+(a.b)/3},g=function(){return 1}";
        assert_eq!(bodies_text(source), ["return a[0]/2+(a.b)/3", "return 1"]);
    }

    #[test]
    fn a_regex_after_a_condition_does_not_shift_the_strings() {
        let source = r#"f=function(a){if(a)/"/.test(a);var s="=>{",t="}",u=/"/.test(a)}"#;
        assert_eq!(bodies_text(source).len(), 1);
        for source in [
            r#"f=function(i){return i++/g("/")}"#,
            r#"f=function(o){return o.return/g("/")}"#,
        ] {
            assert_eq!(
                function_bodies(source).map(|b| b.len()),
                Some(1),
                "{source}"
            );
        }
        // A block or an object: a regex or a division.
        assert!(function_bodies("f=function(){}/2").is_none());
    }

    #[test]
    fn counting_calls_go_after_the_directives() {
        let counted = |body: &str| {
            let source = format!("f=function(){{{body}}}");
            let bodies = function_bodies(&source).unwrap();
            let out = instrument(&source, &bodies)?;
            Some(out["f=function(){".len()..out.len() - 1].to_owned())
        };
        for (body, expected) in [
            ("'use strict';a()", "'use strict';\u{266}(0);a()"),
            (
                " /* ; */ \"use strict\" ;'b';a()",
                " /* ; */ \"use strict\" ;'b';\u{266}(0);a()",
            ),
            ("'use strict'", "\u{266}(0);'use strict'"),
            ("'x'in a&&b()", "\u{266}(0);'x'in a&&b()"),
            ("a();'use strict';", "\u{266}(0);a();'use strict';"),
        ] {
            assert_eq!(counted(body).as_deref(), Some(expected));
        }
        assert_eq!(counted("'use strict'\na()"), None);
    }

    #[test]
    fn unbalanced_source_is_refused() {
        assert!(function_bodies("f=function(){").is_none());
        assert!(function_bodies("var s='open").is_none());
    }

    #[test]
    fn instrumenting_and_cutting_keep_the_rest_of_the_source() {
        let source = "a=function(){return b()};b=function(){return 1};c=function(){d=function(){}}";
        let bodies = function_bodies(source).unwrap();
        assert_eq!(
            instrument(source, &bodies).unwrap(),
            "a=function(){\u{266}(0);return b()};b=function(){\u{266}(1);return 1};\
             c=function(){\u{266}(2);d=function(){\u{266}(3);}}"
        );
        assert_eq!(
            cut(source, &bodies, &[true, true, false, false]),
            "a=function(){return b()};b=function(){return 1};c=function(){\u{271}()}"
        );
    }
}
