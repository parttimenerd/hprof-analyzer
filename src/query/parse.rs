//! OQL parser for the supported subset: a logos-derived lexer feeding a chumsky
//! combinator parser, with ariadne caret diagnostics for error rendering.
//!
//! Public entry points:
//!   - [`parse`] — production parse returning a compact single-line
//!     [`QueryError`] (`unexpected <found> at <line>:<col>`) for programmatic
//!     callers and tests.
//!   - [`parse_or_report`] — same parse but on failure returns a rendered
//!     ariadne diagnostic (caret + red underline) for CLI/REPL display.

use ariadne::{Color, Label, Report, ReportKind, Source};
use chumsky::input::{Stream, ValueInput};
use chumsky::prelude::*;
use logos::Logos;

use crate::query::QueryError;
use crate::query::ast::{
    AggFunc, ArithOp, Attr, CastTarget, ClassSpec, CompareOp, Cte, Expr, FromSource, JoinClause,
    JoinKind, JoinOn, JoinSource, OrderBy, PathOperand, Predicate, Query, RefRole, SelectItem,
    SortDir, UnaryOp, Value, WindowFunc, WindowSpec,
};

/// OQL token kinds, lexed directly by logos.
///   - identifiers may contain `.`, `$`, and a trailing/embedded `*` glob
///   - `@attr` stores the name without the leading `@`
///   - strings are double-quoted, stored without quotes
///   - a bare `*` (not part of an ident) is `Star`
///   - arithmetic operators `+`, `-`, `/`, `*` are dedicated tokens; unary
///     minus is handled at the grammar level (no leading `-` in number literals)
///
/// Derives `Debug, Clone, PartialEq` — chumsky and the tests rely on them.
#[derive(Logos, Debug, Clone, PartialEq)]
#[logos(skip r"[ \t\r\n]+")]
pub enum Token {
    #[token("(")]
    LParen,
    #[token(")")]
    RParen,
    #[token(",")]
    Comma,
    #[token("[")]
    LBracket,
    #[token("]")]
    RBracket,
    #[token(":")]
    Colon,
    #[token("=")]
    Eq,
    #[token("!=")]
    #[token("<>")]
    Ne,
    #[token("<=")]
    Le,
    #[token("<")]
    Lt,
    #[token(">=")]
    Ge,
    #[token(">")]
    Gt,
    #[token("*")]
    Star,
    #[token("+")]
    Plus,
    #[token("-")]
    Minus,
    #[token("/")]
    Divide,
    #[token("%")]
    Percent,
    #[token("||")]
    Concat,
    // A `.` that does not continue an identifier: `classof(x).@name`. Identifier
    // tokens swallow their own dots (`s.value.`), so this only lexes after `)`.
    #[token(".")]
    Dot,

    // @attribute — capture the name after '@' (must be non-empty).
    #[regex(r"@[A-Za-z_][A-Za-z0-9_.$]*", |lex| lex.slice()[1..].to_string())]
    At(String),

    // double-quoted string — supports backslash escapes: \\ → \, \" → ".
    // P-06: old pattern "[^"]*" rejected strings containing escaped quotes.
    #[regex(r#""([^"\\]|\\.)*""#, |lex| {
        let s = lex.slice();
        let inner = &s[1..s.len()-1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => { out.push('\\'); out.push(other); }
                    None => {}
                }
            } else {
                out.push(c);
            }
        }
        out
    })]
    Str(String),

    // Numeric + char literals. All int forms collapse to Int(i64); all float
    // forms to Float(f64) (our Value has no int/long/float/double/char split).
    // Order: float before int so "1.5" isn't split. Char and all int forms all
    // attach to Int. No leading '-': unary minus is a grammar operator.
    //
    // Float: `[digits].[digits]`, `[digits].`, dotless-with-suffix `[digits][fFdD]`,
    // and exponent forms; optional trailing f/F/d/D stripped before parse.
    // priority=4 beats Ident (default 2) so dotless 5F/5D lex as Float, not Ident
    #[regex(
        r"[0-9]+\.[0-9]*([eE][+-]?[0-9]+)?[fFdD]?|[0-9]+([eE][+-]?[0-9]+)[fFdD]?|[0-9]+[fFdD]",
        |lex| {
            let s = lex.slice();
            let core = s.trim_end_matches(['f', 'F', 'd', 'D']);
            core.parse::<f64>().ok()
        },
        priority = 4
    )]
    Float(f64),
    // Hex: 0x… with optional L suffix. Separate token from decimal so that
    // `FROM OBJECTS 0x...` (heap address) vs `FROM OBJECTS 123` (dense index)
    // can be distinguished at parse time. Parsed as u64 then reinterpreted as
    // i64 (bit-preserving) so high-bit heap addresses (> i64::MAX) round-trip.
    #[regex(r"0[xX][0-9a-fA-F]+[lL]?", |lex| {
        let s = lex.slice().trim_end_matches(['l', 'L']);
        u64::from_str_radix(&s[2..], 16).ok().map(|v| v as i64)
    }, priority = 3)]
    HexInt(i64),
    // Char: exactly one char between single quotes, no escapes (MAT CHARACTER_LITERAL).
    // Must sit directly above the `Int` variant: logos attaches each regex to
    // the FOLLOWING variant, and this block accidentally attached to `HexInt`
    // when that variant was inserted above it (making `'a'` lex as HexInt(97)
    // and breaking the char-literal contract everywhere).
    #[regex(r"'[^'\\\n\r]'", |lex| {
        let s = lex.slice();
        s[1..s.len() - 1].chars().next().map(|c| c as i64)
    })]
    // Octal: leading 0 followed by 1+ octal digits, optional L. (Lone `0` and
    // `08`/`09` fall through to the decimal arm — lenient MAT divergence.)
    // leading 0 is a valid octal digit; from_str_radix(_, 8) handles the full slice.
    // Parsed as u64 then bit-reinterpreted as i64 (see hex arm).
    #[regex(r"0[0-7]+[lL]?", |lex| {
        let s = lex.slice().trim_end_matches(['l', 'L']);
        u64::from_str_radix(s, 8).ok().map(|v| v as i64)
    }, priority = 3)]
    // Decimal int/long: digits with optional L. Also catches lone `0`, `08`, `09`.
    // Parsed as u64 then bit-reinterpreted as i64 (see hex arm).
    #[regex(r"[0-9]+[lL]?", |lex| {
        let s = lex.slice().trim_end_matches(['l', 'L']);
        s.parse::<u64>().ok().map(|v| v as i64)
    })]
    Int(i64),

    // identifier / keyword / dotted class or field name, optional embedded '*'
    // glob, optional trailing '[]' pairs so array classes (e.g. `char[]`,
    // `java.lang.String[]`) are nameable in the FROM clause.
    #[regex(r"[A-Za-z_][A-Za-z0-9_.$*]*(\[\])*", |lex| lex.slice().to_string())]
    Ident(String),
}

/// Return a human-readable representation of a token for use in error messages.
/// Punctuation tokens are shown as the literal character(s) (e.g. `'['`);
/// value-carrying tokens show their payload.
fn token_display(t: &Token) -> String {
    match t {
        Token::LParen => "'('".into(),
        Token::RParen => "')'".into(),
        Token::Comma => "','".into(),
        Token::LBracket => "'['".into(),
        Token::RBracket => "']'".into(),
        Token::Colon => "':'".into(),
        Token::Eq => "'='".into(),
        Token::Ne => "'!='".into(),
        Token::Le => "'<='".into(),
        Token::Lt => "'<'".into(),
        Token::Ge => "'>='".into(),
        Token::Gt => "'>'".into(),
        Token::Star => "'*'".into(),
        Token::Plus => "'+'".into(),
        Token::Minus => "'-'".into(),
        Token::Divide => "'/'".into(),
        Token::Percent => "'%'".into(),
        Token::Concat => "'||'".into(),
        Token::Dot => "'.'".into(),
        Token::At(s) => format!("'@{s}'"),
        Token::Str(s) => format!("\"{s}\""),
        Token::Float(f) => format!("{f}"),
        Token::Int(i) => format!("{i}"),
        Token::HexInt(i) => format!("0x{:x}", *i as u64),
        Token::Ident(s) => format!("'{s}'"),
    }
}

/// Tokenize with byte-span tracking, producing the `(Token, SimpleSpan)` stream
/// consumed by the chumsky parser. On an unrecognized byte the error carries the
/// offending offset and slice.
pub fn tokenize_spanned(src: &str) -> Result<Vec<(Token, SimpleSpan)>, String> {
    let mut out = Vec::new();
    // A trailing statement terminator (`SELECT ... ;`) is accepted and ignored:
    // every SQL-trained user and tool appends one. Only the END of the query is
    // trimmed, so token offsets into `src` stay valid.
    let src = src.trim_end_matches(|c: char| c == ';' || c.is_whitespace());
    let mut lex = Token::lexer(src);
    while let Some(res) = lex.next() {
        let span = lex.span();
        match res {
            Ok(tok) => {
                // Split `ident*suffix` (no dot) at the first `*` so that
                // `n*2` parses as multiplication rather than a glob field name.
                // `n*` (glob tail, ends with *) also becomes Ident("n") + Star.
                // Dotted patterns like `java.lang.*` are left intact — they can only
                // appear as class names in FROM/INSTANCEOF/path() contexts where
                // any_ident() is called explicitly.
                if let Token::Ident(ref s) = tok {
                    if let Some(star_idx) = s.find('*') {
                        if !s.contains('.') && star_idx > 0 {
                            let base = s[..star_idx].to_string();
                            let star_pos = span.start + star_idx;
                            out.push((Token::Ident(base), (span.start..star_pos).into()));
                            out.push((Token::Star, (star_pos..star_pos + 1).into()));
                            // Re-lex the suffix after the `*` (e.g. `2` in `n*2`).
                            let suffix_start = star_pos + 1;
                            if suffix_start < span.end {
                                let suffix_src = &src[suffix_start..span.end];
                                let suffix_tokens = tokenize_spanned(suffix_src)?;
                                for (t, s2) in suffix_tokens {
                                    let adjusted: SimpleSpan =
                                        (suffix_start + s2.start..suffix_start + s2.end).into();
                                    out.push((t, adjusted));
                                }
                            }
                            continue;
                        }
                    }
                }
                out.push((tok, (span.start..span.end).into()));
            }
            Err(()) => {
                let slice = &src[span.clone()];
                if slice.starts_with('\'') {
                    // logos stops at the first byte that breaks the char-literal
                    // rule, so `slice` is just the opening `'` plus one char (e.g.
                    // "'f" for 'foo'). Recover the full single-quoted run from the
                    // source to tell an attempted string (SQL habit) from a genuine
                    // bad char literal. OQL strings use double quotes.
                    let rest = &src[span.start + 1..];
                    if let Some(close) = rest.find('\'') {
                        let inner = &rest[..close];
                        if inner.chars().count() != 1 {
                            return Err(format!(
                                "OQL strings use double quotes, not single: write {:?} \
                                 (single quotes are only a one-character literal, e.g. 'a')",
                                inner
                            ));
                        }
                    }
                    return Err(format!(
                        "character literal must contain exactly one character: {slice:?} \
                         (single-quoted, no escapes)"
                    ));
                }
                if slice.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    return Err(format!(
                        "numeric literal out of range for a 64-bit integer (unsigned range, \
                         0..=0xffffffffffffffff): {slice:?}"
                    ));
                }
                return Err(format!(
                    "unexpected character(s) at offset {}: {:?}",
                    span.start,
                    &src[span.clone()]
                ));
            }
        }
    }
    Ok(out)
}

fn ident_ci<'a, I>(
    kw: &'static str,
) -> impl Parser<'a, I, String, extra::Err<Rich<'a, Token>>> + Clone
where
    I: ValueInput<'a, Token = Token, Span = SimpleSpan>,
{
    select! { Token::Ident(s) if s.eq_ignore_ascii_case(kw) => s }.labelled(kw)
}

fn any_ident<'a, I>() -> impl Parser<'a, I, String, extra::Err<Rich<'a, Token>>> + Clone
where
    I: ValueInput<'a, Token = Token, Span = SimpleSpan>,
{
    select! { Token::Ident(s) => s }
}

/// Parses a `name ( ident )` dominator function form, yielding the single alias
/// identifier. A missing/malformed argument (e.g. `dominators()`) produces the
/// actionable `"<name>(x) requires a single alias argument, e.g. <name>(s)"`
/// error the callers assert on.
fn dom_fn<'a, I>(
    name: &'static str,
) -> impl Parser<'a, I, String, extra::Err<Rich<'a, Token>>> + Clone
where
    I: ValueInput<'a, Token = Token, Span = SimpleSpan>,
{
    ident_ci(name)
        .ignore_then(just(Token::LParen))
        .ignore_then(any_ident().or_not())
        .then_ignore(just(Token::RParen))
        .validate(move |arg, e, emitter| match arg {
            Some(a) => a,
            None => {
                emitter.emit(Rich::custom(
                    e.span(),
                    format!("{name}(x) requires a single alias argument, e.g. {name}(s)"),
                ));
                String::new()
            }
        })
}

/// Returns true if `tok` is an identifier matching one of the clause-opening
/// keywords that follow WHERE/HAVING in a SELECT statement.
/// Used as the synchronisation point for predicate-level recovery.
fn is_clause_keyword(tok: &Token) -> bool {
    match tok {
        Token::Ident(s) => matches!(
            s.to_ascii_uppercase().as_str(),
            "GROUP" | "HAVING" | "ORDER" | "LIMIT" | "OFFSET" | "UNION" | "INTERSECT" | "EXCEPT"
        ),
        _ => false,
    }
}

#[allow(clippy::type_complexity)]
pub(crate) fn parser<'a, I>() -> impl Parser<'a, I, Query, extra::Err<Rich<'a, Token>>>
where
    I: ValueInput<'a, Token = Token, Span = SimpleSpan>,
{
    // attribute: [alias.]@built-in | classof(x) | bare field
    //
    // `@attr`, optionally alias-qualified as `alias.@attr`. The greedy ident
    // regex swallows the trailing `.`, so `s.@objectId` tokenizes as `Ident("s.")`
    // then `At("objectId")`; consume the optional trailing-dot prefix here so it
    // is not swallowed as a `Field`. A prefix of exactly one segment (`s.`) is the
    // FROM alias and is dropped. A MULTI-segment prefix (`s.value.`) carries
    // reference hops before the `@attr` tail (e.g. `s.value.@length`): the
    // segments are kept as raw `RefPath` hops here and `normalize_attr` strips the
    // leading alias hop once the FROM alias is known. Unknown names emit an
    // actionable error but still yield a placeholder so the `@`-token stays
    // committed (no backtracking into the bare-field arm, which would otherwise
    // mask the `unknown @attribute` message).
    let at_attr = select! { Token::Ident(p) if p.ends_with('.') => p }
        .or_not()
        .then(select! { Token::At(name) => name })
        .validate(|(prefix, name): (Option<String>, String), e, emitter| {
            let base = match name.as_str() {
                "objectId" | "index" => Attr::ObjectId,
                "objectAddress" => Attr::ObjectAddress,
                "usedHeapSize" | "shallowHeapSize" | "shallowSize" => Attr::UsedHeapSize,
                "retainedHeapSize" | "retainedHeap" => Attr::RetainedHeapSize,
                "displayName" | "class" => Attr::DisplayName,
                // `@name` walks the `name` instance field and decodes it as a String.
                // For Thread objects this returns the thread name; for objects with no
                // `name` field (or a non-String `name`) it returns Null.
                // The `name` hop is the FROM object's own field: it carries a marker head that
                // `normalize_attr` removes, so an alias in scope does not turn it into a foreign
                // (correlated) path.
                "name" => Attr::RefPath {
                    hops: vec![SELF_HOP.to_string(), "name".to_string()],
                    tail: Box::new(Attr::ToString("name".to_string())),
                    role: crate::query::ast::RefRole::ProjectionOnly,
                },
                // Compatibility aliases used by MAT examples/docs.
                // Equivalent to decoding the display text of the current object.
                "valueString" | "displayString" => Attr::ToString(String::new()),
                "length" => Attr::Length,
                "inbounds" => Attr::Inbounds,
                "outbounds" => Attr::Outbounds,
                "valueArray" => Attr::ValueArray,
                "referenceArray" => Attr::ReferenceArray,
                "GCRoots" => Attr::GcRoots,
                "GCRootInfo" | "info" => Attr::GcRootInfo,
                "root" => Attr::IsGcRoot,
                "category" => Attr::Category,
                "dominatorClass" => Attr::DominatorClass,
                "dominatorDepth" => Attr::DominatorDepth,
                "superclass" => Attr::Superclass,
                "collectionSize" => Attr::CollectionSize,
                "fillRatio" => Attr::FillRatio,
                other => {
                    // Suggest the nearest known @attribute on a typo
                    // (@objectAdress -> @objectAddress). ATTRIBUTES carries the
                    // `@`-prefixed names; match against the bare form.
                    let msg = match did_you_mean(
                        other,
                        ATTRIBUTES.iter().map(|a| a.trim_start_matches('@')),
                    ) {
                        Some(s) => format!("unknown @attribute: @{other} — did you mean `@{s}`?"),
                        None => format!("unknown @attribute: @{other}"),
                    };
                    emitter.emit(Rich::custom(e.span(), msg));
                    Attr::ObjectId
                }
            };
            // A prefix with intermediate segments (more than the leading alias)
            // is a reference path: `s.value.@length` → hops carry `["s","value"]`
            // (raw); `normalize_attr` strips the leading alias. A single-segment
            // prefix (`s.`) is just the alias and carries no hops → bare attr.
            match prefix {
                Some(p) => {
                    let segs: Vec<String> = p
                        .trim_end_matches('.')
                        .split('.')
                        .map(str::to_string)
                        .collect();
                    if segs.len() >= 2 {
                        Attr::RefPath {
                            hops: segs,
                            tail: Box::new(base),
                            role: RefRole::ProjectionOnly,
                        }
                    } else {
                        base
                    }
                }
                None => base,
            }
        });
    // `classof(x)` / `classof(x.f.g)` (+ optional MAT `.@name` suffix): class of the
    // FROM object, or of the object a field path walks to. The path form lowers to
    // a RefPath with a ClassOf tail (leading alias stripped by `normalize_attr`).
    let classof_attr = ident_ci("classof")
        .or(ident_ci("class_name"))
        .ignore_then(just(Token::LParen))
        .ignore_then(any_ident())
        .then_ignore(just(Token::RParen))
        .then_ignore(
            just(Token::Dot)
                .ignore_then(
                    select! { Token::At(n) if matches!(n.as_str(), "name" | "className") => () },
                )
                .or_not(),
        )
        .map(|arg: String| {
            if arg.contains('.') {
                Attr::RefPath {
                    hops: arg
                        .trim_end_matches('.')
                        .split('.')
                        .map(str::to_string)
                        .collect(),
                    tail: Box::new(Attr::ClassOf),
                    role: crate::query::ast::RefRole::ProjectionOnly,
                }
            } else {
                Attr::ClassOf
            }
        });
    let attr = at_attr
        .or(classof_attr)
        .or(dom_fn("dominators").map(Attr::Dominators))
        .or(dom_fn("pathToRoot").map(Attr::PathToRoot))
        .or(dom_fn("dominatorof").map(Attr::DominatorOf))
        .or(dom_fn("toString").map(Attr::ToString))
        .or(any_ident().map(Attr::Field))
        .labelled("attribute");

    // Arithmetic expression combinator: precedence-climbing over attr/literal primaries.
    // Defined here (after `attr`) so it can be reused in both the SELECT item and the
    // WHERE compare production. Bool/null ARE included as primaries so that compare
    // expressions like `flag = true` and `x != null` still parse. A bare single-leaf
    // expr is folded back to `SelectItem::Attr` by the caller; this combinator always
    // returns `Expr`.
    let expr = recursive(|expr| {
        let lit = select! {
            Token::Int(n) => Value::Int(n),
            Token::HexInt(n) => Value::Int(n),
            Token::Float(f) => Value::Float(f),
            Token::Str(s) => Value::Str(s),
            Token::Ident(s) if s.eq_ignore_ascii_case("true") => Value::Bool(true),
            Token::Ident(s) if s.eq_ignore_ascii_case("false") => Value::Bool(false),
            Token::Ident(s) if s.eq_ignore_ascii_case("null") => Value::Null,
        }
        .map(Expr::Lit);

        let tohex = ident_ci("toHex")
            .ignore_then(just(Token::LParen))
            .ignore_then(expr.clone())
            .then_ignore(just(Token::RParen))
            .map(|arg| Expr::Attr(Attr::ToHex(Box::new(arg))));

        let coalesce_expr = ident_ci("COALESCE")
            .ignore_then(just(Token::LParen))
            .ignore_then(
                expr.clone()
                    .separated_by(just(Token::Comma))
                    .collect::<Vec<_>>(),
            )
            .then_ignore(just(Token::RParen))
            .validate(|args, e, emitter| {
                if args.is_empty() {
                    emitter.emit(Rich::custom(
                        e.span(),
                        "COALESCE requires at least one argument",
                    ));
                }
                Expr::Coalesce(args)
            });

        let nullif_expr = ident_ci("NULLIF")
            .ignore_then(just(Token::LParen))
            .ignore_then(expr.clone())
            .then_ignore(just(Token::Comma))
            .then(expr.clone())
            .then_ignore(just(Token::RParen))
            .map(|(lhs, rhs)| Expr::NullIf {
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            });

        let cast_target = ident_ci("INT")
            .or(ident_ci("INTEGER"))
            .to(CastTarget::Int)
            .or(ident_ci("FLOAT")
                .or(ident_ci("DOUBLE"))
                .to(CastTarget::Float))
            .or(ident_ci("STRING")
                .or(ident_ci("VARCHAR"))
                .to(CastTarget::Str))
            .or(ident_ci("BOOL")
                .or(ident_ci("BOOLEAN"))
                .to(CastTarget::Bool));

        let cast_expr = ident_ci("CAST")
            .ignore_then(just(Token::LParen))
            .ignore_then(expr.clone())
            .then_ignore(ident_ci("AS"))
            .then(cast_target)
            .then_ignore(just(Token::RParen))
            .map(|(inner, target)| Expr::Cast {
                expr: Box::new(inner),
                target,
            });

        // SQL-style string functions parsed as method calls so they flow through
        // the existing `dispatch_method` path without a new AST variant.
        // LOWER(expr), UPPER(expr), TRIM(expr), LTRIM(expr), RTRIM(expr), LENGTH(expr)
        // → Expr::Method { receiver: expr, name: "<lower-cased>", args: [] }
        // NOTE: SQL LENGTH maps to the internal method name "strlen" to avoid
        // clashing with the existing "length" arm in dispatch_method, which
        // returns the Java array/string @length attribute (object-level), not
        // the character count of an arbitrary string expression result.
        let string_fn_1arg = ident_ci("LOWER")
            .to("lower")
            .or(ident_ci("UPPER").to("upper"))
            .or(ident_ci("TRIM").to("trim"))
            .or(ident_ci("LTRIM").to("ltrim"))
            .or(ident_ci("RTRIM").to("rtrim"))
            .or(ident_ci("LENGTH").to("strlen"))
            .then_ignore(just(Token::LParen))
            .then(expr.clone())
            .then_ignore(just(Token::RParen))
            .map(|(name, arg): (&str, Expr)| Expr::Method {
                receiver: Box::new(arg),
                name: name.to_string(),
                args: vec![],
            });

        // SUBSTR(expr, start [, length]) / SUBSTRING(expr, start [, length])
        // → Expr::Method { receiver: expr, name: "substr", args: [start] }
        //   or args: [start, length]
        let substr_fn = ident_ci("SUBSTR")
            .or(ident_ci("SUBSTRING"))
            .ignore_then(just(Token::LParen))
            .ignore_then(expr.clone())
            .then_ignore(just(Token::Comma))
            .then(expr.clone())
            .then(just(Token::Comma).ignore_then(expr.clone()).or_not())
            .then_ignore(just(Token::RParen))
            .map(|((receiver, start), len)| {
                let mut args = vec![start];
                if let Some(l) = len {
                    args.push(l);
                }
                Expr::Method {
                    receiver: Box::new(receiver),
                    name: "substr".to_string(),
                    args,
                }
            });

        // CONCAT(expr, expr [, expr]*) — at least two args; the first becomes
        // the receiver and the rest are args, so concat dispatches naturally.
        let concat_fn = ident_ci("CONCAT")
            .ignore_then(just(Token::LParen))
            .ignore_then(
                expr.clone()
                    .separated_by(just(Token::Comma))
                    .at_least(2)
                    .collect::<Vec<_>>(),
            )
            .then_ignore(just(Token::RParen))
            .map(|mut args| {
                let receiver = args.remove(0);
                Expr::Method {
                    receiver: Box::new(receiver),
                    name: "concat".to_string(),
                    args,
                }
            });

        // STARTSWITH(a, b) / ENDSWITH(a, b) / CONTAINS(a, b): the function form of the methods.
        let text2_fn = select! {
            Token::Ident(s) if matches!(s.to_ascii_lowercase().as_str(), "startswith" | "endswith" | "contains") => s
        }
        .then_ignore(just(Token::LParen))
        .then(expr.clone())
        .then_ignore(just(Token::Comma))
        .then(expr.clone())
        .then_ignore(just(Token::RParen))
        .map(|((name, a), b): ((String, Expr), Expr)| {
            let name = match name.to_ascii_lowercase().as_str() {
                "startswith" => "startsWith",
                "endswith" => "endsWith",
                _ => "contains",
            };
            Expr::Method {
                receiver: Box::new(a),
                name: name.to_string(),
                args: vec![b],
            }
        });

        // REPLACE(expr, search, replacement)
        let replace_fn = ident_ci("REPLACE")
            .ignore_then(just(Token::LParen))
            .ignore_then(expr.clone())
            .then_ignore(just(Token::Comma))
            .then(expr.clone())
            .then_ignore(just(Token::Comma))
            .then(expr.clone())
            .then_ignore(just(Token::RParen))
            .map(|((receiver, search), replacement)| Expr::Method {
                receiver: Box::new(receiver),
                name: "replace".to_string(),
                args: vec![search, replacement],
            });

        // `receiver.name(args)` — the greedy Ident regex swallows `s.getName` as a
        // single token. We match any dotted ident (contains `.`, does NOT end with
        // `.`) immediately followed by `(…)`, splitting on the last `.` to separate
        // the receiver alias from the method name. Zero-arg → empty Vec.
        let method_call = select! {
            Token::Ident(s) if s.contains('.') && !s.ends_with('.') => s
        }
        .then(
            just(Token::LParen)
                .ignore_then(
                    expr.clone()
                        .separated_by(just(Token::Comma))
                        .collect::<Vec<_>>(),
                )
                .then_ignore(just(Token::RParen)),
        )
        .map(|(dotted, args): (String, Vec<Expr>)| {
            let Some((recv, meth)) = dotted.rsplit_once('.') else {
                return Expr::Lit(Value::Null);
            };
            Expr::Method {
                receiver: Box::new(Expr::Attr(Attr::Field(recv.to_string()))),
                name: meth.to_string(),
                args,
            }
        });

        // `COUNT(*)`, `SUM(@field)`, etc. used in HAVING position.
        // Parses the same syntax as the select-item `agg` arm but produces
        // `Expr::Aggregate` so it can appear on either side of a comparison.
        // `COUNT(DISTINCT x)` is accepted too (same shape as the select-item
        // `count_distinct` arm) — previously it failed to parse here with a
        // cryptic "unexpected '@attr'".
        let agg_star = just(Token::Star).to(SelectItem::Star);
        // The argument is a plain attribute or an arithmetic expression over them
        // (`HAVING SUM(i.qty + 1) > 0`), like in the select list.
        let agg_attr_arg = expr.clone().map(|e| match e {
            Expr::Attr(a) => SelectItem::Attr(a),
            other => SelectItem::Expr(Box::new(other)),
        });
        let agg_arg = agg_star.or(agg_attr_arg);
        let having_count_distinct = ident_ci("COUNT")
            .ignore_then(just(Token::LParen))
            .ignore_then(ident_ci("DISTINCT"))
            .ignore_then(attr.clone().map(SelectItem::Attr))
            .then_ignore(just(Token::RParen))
            .map(|arg| Expr::Aggregate {
                func: AggFunc::CountDistinct,
                arg: Box::new(arg),
            });
        let agg_expr_arm = having_count_distinct.or(select! {
            Token::Ident(s) if agg_func(&s).is_some() => agg_func(&s).unwrap(),
        }
        .then_ignore(just(Token::LParen))
        .then(agg_arg)
        .then_ignore(just(Token::RParen))
        .map(|(func, arg)| Expr::Aggregate {
            func,
            arg: Box::new(arg),
        }));

        let primary = agg_expr_arm
            .or(method_call)
            .or(cast_expr)
            .or(string_fn_1arg)
            .or(substr_fn)
            .or(concat_fn)
            .or(text2_fn)
            .or(replace_fn)
            .or(coalesce_expr)
            .or(nullif_expr)
            .or(tohex)
            .or(lit)
            .or(just(Token::LParen)
                .ignore_then(expr.clone())
                .then_ignore(just(Token::RParen))
                .recover_with(via_parser(nested_delimiters(
                    Token::LParen,
                    Token::RParen,
                    [(Token::LBracket, Token::RBracket)],
                    |_span| Expr::Lit(Value::Null),
                ))))
            .or(
                // `attr[expr]` (index) or `attr[start:end]` (slice), or bare `attr`.
                attr.clone()
                    .then(
                        just(Token::LBracket)
                            .ignore_then(
                                // Optional start expression (None for `[:end]`).
                                expr.clone().or_not().then(
                                    just(Token::Colon)
                                        .ignore_then(expr.clone().or_not())
                                        .or_not(),
                                ),
                            )
                            .then_ignore(just(Token::RBracket))
                            .or_not(),
                    )
                    .map(|(base, postfix)| {
                        let attr_val = match postfix {
                            None => base,
                            Some((Some(idx_expr), None)) => {
                                // `base[idx]` — single index (no colon)
                                Attr::ArrayIndex {
                                    base: Box::new(base),
                                    index: Box::new(idx_expr),
                                }
                            }
                            Some((start, Some(end))) => {
                                // `base[start:end]` / `base[:end]` / `base[start:]`
                                Attr::ArraySlice {
                                    base: Box::new(base),
                                    start: start.map(Box::new),
                                    end: end.map(Box::new),
                                }
                            }
                            Some((None, None)) => {
                                // bare `[]` without colon — treat as identity (unusual)
                                base
                            }
                        };
                        Expr::Attr(attr_val)
                    }),
            );

        let unary = just(Token::Minus)
            .to(UnaryOp::Neg)
            .or(just(Token::Plus).to(UnaryOp::Pos))
            .or_not()
            .then(primary)
            .map(|(u, p)| match u {
                None | Some(UnaryOp::Pos) => p,
                Some(UnaryOp::Neg) => match p {
                    // Use wrapping_neg to handle i64::MIN without overflow panic (OQL-67).
                    Expr::Lit(Value::Int(n)) => Expr::Lit(Value::Int(n.wrapping_neg())),
                    Expr::Lit(Value::Float(f)) => Expr::Lit(Value::Float(-f)),
                    other => Expr::Unary {
                        op: UnaryOp::Neg,
                        arg: Box::new(other),
                    },
                },
            });

        let mul = unary.clone().foldl(
            just(Token::Star)
                .to(ArithOp::Mul)
                .or(just(Token::Divide).to(ArithOp::Div))
                .or(just(Token::Percent).to(ArithOp::Mod))
                .then(unary)
                .repeated(),
            |lhs, (op, rhs)| Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            },
        );

        let add = mul.clone().foldl(
            just(Token::Plus)
                .to(ArithOp::Add)
                .or(just(Token::Minus).to(ArithOp::Sub))
                .then(mul)
                .repeated(),
            |lhs, (op, rhs)| Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            },
        );

        // String concatenation operator || treated as CONCAT function
        add.clone()
            .foldl(just(Token::Concat).then(add).repeated(), |lhs, (_, rhs)| {
                Expr::Method {
                    receiver: Box::new(lhs),
                    name: "concat".to_string(),
                    args: vec![rhs],
                }
            })
    });

    // Symbolic comparison operators tokenized by logos.
    let sym_op = select! {
        Token::Eq => CompareOp::Eq,
        Token::Ne => CompareOp::Ne,
        Token::Lt => CompareOp::Lt,
        Token::Le => CompareOp::Le,
        Token::Gt => CompareOp::Gt,
        Token::Ge => CompareOp::Ge,
    };
    // Word operators `LIKE` and `NOT LIKE` (Java-regex full-match; see
    // `compare_values`). `NOT LIKE` is a two-token operator sequence that sits in
    // OPERATOR position (right after the attribute LHS), which is structurally
    // distinct from prefix `NOT` wrapping a whole predicate — prefix `NOT` is
    // handled by the `not` combinator before any attribute is seen, so the two
    // never collide. Try `NOT LIKE` before bare `LIKE`.
    let not_like = ident_ci("NOT")
        .ignore_then(ident_ci("LIKE"))
        .to(CompareOp::NotLike);
    let like = ident_ci("LIKE").to(CompareOp::Like);
    let op = sym_op.or(not_like).or(like).labelled("comparison operator");

    // Optional `AS RETAINED SET` select modifier at the SELECT level.
    // `RETAINED` is only reserved in this position (before or after the select list);
    // inside a select item, `AS retained` is a valid column alias.
    let retained_set = ident_ci("AS")
        .ignore_then(ident_ci("RETAINED"))
        .ignore_then(
            ident_ci("SET").to(true).or(any().or_not().validate(|_, e, emitter| {
                emitter.emit(Rich::custom(
                    e.span(),
                    "expected SET after 'AS RETAINED' (usage: SELECT <expr> AS RETAINED SET FROM ...). \
                     Did you mean `AS RETAINED SET`?",
                ));
                true
            })),
        )
        .or_not()
        .map(|r| r.unwrap_or(false));

    let base_query = recursive(|base_query| {
        // FROM target: a parenthesized subquery `( <base_query> )`, or a class
        // pattern. INSTANCEOF applies only to the class form. UNION is not
        // reachable inside the parens (base_query has no UNION tail), so
        // `UNION` inside a subquery fails to parse — the intended rejection.
        let from_subquery = just(Token::LParen)
            .ignore_then(base_query.clone())
            .then_ignore(just(Token::RParen))
            .map(|inner: Query| FromSource::Subquery(Box::new(inner)));
        let from_class = ident_ci("INSTANCEOF")
            .or_not()
            .map(|i| i.is_some())
            .then(
                any_ident()
                    .then(just(Token::Star).or_not())
                    .map(|(mut name, star): (String, _)| {
                        if star.is_some() {
                            name.push('*');
                        }
                        (name, false)
                    })
                    .labelled("class name")
                    .or(select! { Token::Str(s) => (s, true) }.labelled("class regex")),
            )
            .validate(|(instanceof, (class_name, is_regex)), e, emitter| {
                if instanceof && is_regex {
                    emitter.emit(Rich::custom(
                        e.span(),
                        "INSTANCEOF requires a bare class name, not a quoted regex \
                         (usage: FROM INSTANCEOF java.lang.Object, or drop INSTANCEOF \
                         and use FROM \"<regex>\" for regex matching)",
                    ));
                }
                FromSource::Class(ClassSpec {
                    instanceof,
                    class_name,
                    is_regex,
                })
            });
        // `FROM OBJECTS <address-or-index>`: hex literals (0x…) are heap
        // addresses resolved via the address→dense-index map; decimal literals
        // are dense indices used directly (matching `@objectId` OQL values).
        let from_object = select! {
            Token::HexInt(n) => FromSource::Object { id: n as u64, is_addr: true },
            Token::Int(n) => FromSource::Object { id: n as u64, is_addr: false },
        };
        // `FROM INSTANCEOF <address>` is a common mistake: INSTANCEOF takes a
        // class, not an address. Detect INSTANCEOF followed by an int and emit an
        // actionable error rather than a bare parse failure.
        let instanceof_addr = ident_ci("INSTANCEOF")
            .ignore_then(select! { Token::Int(_) | Token::HexInt(_) => () })
            .validate(|_, e, emitter| {
                emitter.emit(Rich::custom(
                    e.span(),
                    "INSTANCEOF <address> is not supported; use INSTANCEOF <class> \
                     (e.g. FROM INSTANCEOF java.lang.Thread)",
                ));
                FromSource::Object {
                    id: 0,
                    is_addr: true,
                }
            });
        // `FROM OBJECTS (<expr>)` (arithmetic/boolean seed expressions) is a
        // deferred MAT feature. A leading `(` here (after OBJECTS was consumed and
        // it is NOT a `( SELECT ... )` subquery) means a not-yet-supported seed
        // expression. `from_subquery` is tried first (see `from_source`), so this
        // only fires for a `(` that failed to parse as a subquery.
        let from_object_expr = just(Token::LParen).rewind().validate(|_, e, emitter| {
            emitter.emit(Rich::custom(
                e.span(),
                "arithmetic/boolean FROM-OBJECTS expressions are not yet supported; \
                 use FROM OBJECTS <address> (e.g. FROM OBJECTS 0x1295e2f8) or FROM <class>",
            ));
            FromSource::Object {
                id: 0,
                is_addr: true,
            }
        });
        // `FROM ENTRIES <ClassName>` — iterate over the logical elements of a
        // known collection class (e.g. `java.util.ArrayList`). Each row is one
        // element reference.
        let from_entries = ident_ci("ENTRIES")
            .ignore_then(any_ident().labelled("collection class name"))
            .map(|class| FromSource::Entries { class });
        // `FROM __classes__ [AS alias]` etc. — virtual tables materialized from
        // pipeline data (class histogram, GC roots, thread records). Mirrors the
        // JOIN-RHS grammar: a double-underscore-delimited identifier, optional
        // `AS alias`. The stored name is delimiter-stripped ("classes"), and any
        // unknown `__name__` is kept so plan time can reject it with an explicit
        // "not supported" error instead of silently matching 0 heap classes.
        let from_vtable = any_ident()
            .filter(|s: &String| s.starts_with("__") && s.ends_with("__") && s.len() > 4)
            .then(
                // Optional alias: `AS alias` or a bare non-reserved ident.
                // Mirrors the FROM-alias grammar so `LIMIT`/`WHERE`/etc. are not
                // swallowed as an alias.
                ident_ci("AS")
                    .ignore_then(any_ident())
                    .or(any_ident().and_is(reserved_ident().not()))
                    .or_not(),
            )
            .map(|(name, alias)| FromSource::VirtualTable {
                name: name.trim_matches('_').to_string(),
                alias: alias.unwrap_or_default(),
            });
        // `FROM (VALUES (v1, v2, ...), ...) AS alias(col1, col2, ...)` — inline table.
        // Parsed BEFORE from_subquery since both start with '(', but this is nested
        // inside the FROM block after "FROM" is already consumed, so we just need to
        // distinguish `(VALUES ...)` from `(SELECT ...)`.
        // Literal values allowed in a VALUES row.
        let value_lit = {
            let lit_val = select! {
                Token::Int(n) => Value::Int(n),
                Token::HexInt(n) => Value::Int(n),
                Token::Float(f) => Value::Float(f),
                Token::Str(s) => Value::Str(s),
            };
            // Negative numeric literals: `-42` lexes as Minus + Int; `-0.0` as Minus + Float.
            // Use wrapping_neg for Int to handle -i64::MIN without panic (OQL-67).
            let neg_lit = just(Token::Minus).ignore_then(select! {
                Token::Int(n) => Value::Int(n.wrapping_neg()),
                Token::HexInt(n) => Value::Int(n.wrapping_neg()),
                Token::Float(f) => Value::Float(-f),
            });
            let null_val = ident_ci("NULL").to(Value::Null);
            let bool_val = ident_ci("TRUE")
                .to(Value::Bool(true))
                .or(ident_ci("FALSE").to(Value::Bool(false)));
            null_val.or(bool_val).or(neg_lit).or(lit_val)
        };
        let values_row = just(Token::LParen)
            .ignore_then(
                value_lit
                    .clone()
                    .separated_by(just(Token::Comma))
                    .at_least(1)
                    .collect::<Vec<_>>(),
            )
            .then_ignore(just(Token::RParen));
        let from_values = just(Token::LParen)
            .ignore_then(
                ident_ci("VALUES").ignore_then(
                    values_row
                        .separated_by(just(Token::Comma))
                        .at_least(1)
                        .collect::<Vec<_>>(),
                ),
            )
            .then_ignore(just(Token::RParen))
            .then_ignore(ident_ci("AS").or_not())
            .then(any_ident().labelled("VALUES table alias"))
            .then_ignore(just(Token::LParen))
            .then(
                any_ident()
                    .separated_by(just(Token::Comma))
                    .at_least(1)
                    .collect::<Vec<_>>(),
            )
            .then_ignore(just(Token::RParen))
            .validate(|((rows, alias), columns), e, emitter| {
                validate_values_arity(&rows, &columns, &alias, e.span(), emitter);
                FromSource::Values {
                    rows,
                    alias,
                    columns,
                }
            });
        let from_source = from_values
            .or(from_subquery)
            .or(from_object)
            .or(instanceof_addr)
            .or(from_object_expr)
            .or(from_entries)
            .or(from_vtable)
            .or(from_class);

        // Predicate grammar. Defined inside the `base_query` recursive closure so
        // the `IN (<subquery>)` alternative can reuse `base_query` for the inner
        // (non-correlated) query. UNION is unreachable inside the parens, so
        // `IN (... UNION ...)` fails to parse — the intended rejection.
        let predicate = recursive(|pred| {
            let paren = just(Token::LParen)
                .ignore_then(pred.clone())
                .then_ignore(just(Token::RParen))
                .recover_with(via_parser(nested_delimiters(
                    Token::LParen,
                    Token::RParen,
                    [(Token::LBracket, Token::RBracket)],
                    |_span| Predicate::Bool(true),
                )));
            let instanceof = attr
                .clone()
                .then_ignore(ident_ci("INSTANCEOF"))
                .then(any_ident())
                .try_map(|(lhs, cname), span| match lhs {
                    // `x INSTANCEOF C` tests the row object itself. A path or field on
                    // the left used to be dropped silently (the row was tested instead).
                    Attr::Field(n) if !n.contains('.') => Ok(Predicate::InstanceOf(cname)),
                    _ => Err(Rich::custom(
                        span,
                        "INSTANCEOF supports only the FROM alias on its left side \
                         (`x INSTANCEOF C`); `x.field INSTANCEOF C` is not supported",
                    )),
                });
            let in_subquery = attr
                .clone()
                .then(
                    ident_ci("NOT")
                        .then_ignore(ident_ci("IN"))
                        .to(true)
                        .or(ident_ci("IN").to(false)),
                )
                .then_ignore(just(Token::LParen))
                .then(base_query.clone())
                .then_ignore(just(Token::RParen))
                .map(|((lhs, negated), inner): ((Attr, bool), Query)| {
                    let pred = Predicate::InSubquery {
                        lhs,
                        inner: Box::new(inner),
                    };
                    if negated {
                        Predicate::Not(Box::new(pred))
                    } else {
                        pred
                    }
                });
            // `expr IN (v1, v2, …)` — value-list form (desugars to OR chain of = compares).
            // Must be tried before `compare` so `IN` is not parsed as a field name.
            // Uses `expr` (not just `attr`) so `toString(s) IN (…)` works.
            // Also handles `NOT IN (…)` (negated IN list).
            let in_list = {
                let lit_val = select! {
                    Token::Int(n) => Value::Int(n),
                    Token::HexInt(n) => Value::Int(n),
                    Token::Float(f) => Value::Float(f),
                    Token::Str(s) => Value::Str(s),
                };
                // P-07: allow negative literals like -1, -3.14 in IN(…) lists.
                let neg_lit = just(Token::Minus).ignore_then(select! {
                    Token::Int(n) => Value::Int(-n),
                    Token::HexInt(n) => Value::Int(-n),
                    Token::Float(f) => Value::Float(-f),
                });
                let null_val = ident_ci("NULL").to(Value::Null);
                let bool_val = ident_ci("TRUE")
                    .to(Value::Bool(true))
                    .or(ident_ci("FALSE").to(Value::Bool(false)));
                let val = null_val.or(bool_val).or(neg_lit).or(lit_val);
                let not_in = ident_ci("NOT").then_ignore(ident_ci("IN")).to(true);
                let just_in = ident_ci("IN").to(false);
                let in_kw = not_in.or(just_in);
                expr.clone()
                    .then(in_kw)
                    .then_ignore(just(Token::LParen))
                    .then(
                        val.clone()
                            .then(
                                just(Token::Comma)
                                    .ignore_then(val)
                                    .repeated()
                                    .collect::<Vec<_>>(),
                            )
                            .map(|(first, rest)| {
                                let mut vals = vec![first];
                                vals.extend(rest);
                                vals
                            }),
                    )
                    .then_ignore(just(Token::RParen))
                    .map(|((lhs, negated), vals): ((Expr, bool), Vec<Value>)| {
                        if negated {
                            // NOT IN: desugar to AND chain of != compares
                            let mut terms = vals.into_iter().map(|v| Predicate::Compare {
                                lhs: lhs.clone(),
                                op: CompareOp::Ne,
                                rhs: Expr::Lit(v),
                            });
                            let first = terms.next().unwrap_or(Predicate::Compare {
                                lhs: lhs.clone(),
                                op: CompareOp::Ne,
                                rhs: Expr::Lit(Value::Null),
                            });
                            terms.fold(first, |acc, t| Predicate::And(Box::new(acc), Box::new(t)))
                        } else {
                            // IN: desugar to OR chain of = compares
                            let mut terms = vals.into_iter().map(|v| Predicate::Compare {
                                lhs: lhs.clone(),
                                op: CompareOp::Eq,
                                rhs: Expr::Lit(v),
                            });
                            let first = terms.next().unwrap_or(Predicate::Compare {
                                lhs: lhs.clone(),
                                op: CompareOp::Eq,
                                rhs: Expr::Lit(Value::Null),
                            });
                            terms.fold(first, |acc, t| Predicate::Or(Box::new(acc), Box::new(t)))
                        }
                    })
            };
            let compare = expr.clone().then(op).then(expr.clone()).validate(
                |((lhs, op), rhs), e, emitter| {
                    // LIKE/NOT LIKE RHS must be a string literal (MAT parity).
                    if matches!(op, CompareOp::Like | CompareOp::NotLike)
                        && !matches!(&rhs, Expr::Lit(Value::Str(_)))
                    {
                        emitter.emit(Rich::custom(
                            e.span(),
                            "LIKE right-hand side must be a string literal, \
                             e.g. LIKE \"java\\\\..*\"",
                        ));
                    }
                    Predicate::Compare { lhs, op, rhs }
                },
            );
            // `expr BETWEEN a AND b` desugars to `expr >= a AND expr <= b`.
            // `expr NOT BETWEEN a AND b` desugars to `expr < a OR expr > b`.
            // Must be tried before `compare` so `AND` is not consumed as a
            // boolean AND continuation.
            let between_kw = ident_ci("NOT")
                .then_ignore(ident_ci("BETWEEN"))
                .to(true)
                .or(ident_ci("BETWEEN").to(false));
            let between_pred = expr
                .clone()
                .then(between_kw)
                .then(expr.clone())
                .then_ignore(ident_ci("AND"))
                .then(expr.clone())
                .map(|(((subject, negated), lo), hi)| {
                    if negated {
                        Predicate::Or(
                            Box::new(Predicate::Compare {
                                lhs: subject.clone(),
                                op: CompareOp::Lt,
                                rhs: lo,
                            }),
                            Box::new(Predicate::Compare {
                                lhs: subject,
                                op: CompareOp::Gt,
                                rhs: hi,
                            }),
                        )
                    } else {
                        Predicate::And(
                            Box::new(Predicate::Compare {
                                lhs: subject.clone(),
                                op: CompareOp::Ge,
                                rhs: lo,
                            }),
                            Box::new(Predicate::Compare {
                                lhs: subject,
                                op: CompareOp::Le,
                                rhs: hi,
                            }),
                        )
                    }
                });
            // `expr IS NULL` / `expr IS NOT NULL` — SQL-standard null-check sugar.
            // Desugars to `expr = null` / `expr != null`.
            let is_null = expr
                .clone()
                .then_ignore(ident_ci("IS"))
                .then(ident_ci("NOT").or_not().map(|n| n.is_some()))
                .then_ignore(ident_ci("NULL"))
                .map(|(lhs, negated)| Predicate::Compare {
                    lhs,
                    op: if negated {
                        CompareOp::IsNotNull
                    } else {
                        CompareOp::IsNull
                    },
                    rhs: Expr::Lit(Value::Null),
                });
            // `in_subquery` before `compare` so `IN` isn't consumed as a bare field.
            // `between_pred` before `compare` so `BETWEEN ... AND` is not split.
            // `exists_pred` (bare EXISTS) before `compare` so EXISTS is not confused with a field.
            // `is_null` before `compare` so IS is not confused with a field/typo.
            let exists_pred = ident_ci("EXISTS")
                .ignore_then(just(Token::LParen))
                .ignore_then(base_query.clone())
                .then_ignore(just(Token::RParen))
                .map(|inner| Predicate::Exists {
                    inner: Box::new(inner),
                    negated: false,
                });
            let bool_lit = ident_ci("TRUE")
                .to(Predicate::Bool(true))
                .or(ident_ci("FALSE").to(Predicate::Bool(false)));
            // `@root` as a bare boolean predicate: desugars to `@root = true`.
            // MAT OQL supports `WHERE @root` as shorthand for filtering GC-rooted objects.
            // `@root` resolves to Bool(true/false), never Null, so IS NOT NULL would
            // pass every object; the correct desugar is an equality check against true.
            // Placed after `compare` so `@root = true` still parses via the compare arm.
            let bare_root =
                select! { Token::At(name) if name == "root" => () }.map(|_| Predicate::Compare {
                    lhs: Expr::Attr(Attr::IsGcRoot),
                    op: CompareOp::Eq,
                    rhs: Expr::Lit(Value::Bool(true)),
                });
            let primary = paren
                .or(bool_lit)
                .or(instanceof)
                .or(in_subquery)
                .or(in_list)
                .or(between_pred)
                .or(is_null)
                .or(exists_pred)
                .or(compare)
                .or(bare_root);
            let not = recursive(|not| {
                // `NOT EXISTS (...)` must be tried before the general `NOT <pred>` recursive
                // arm so the `EXISTS` keyword is not mistakenly parsed as a predicate.
                let not_exists = ident_ci("NOT")
                    .ignore_then(ident_ci("EXISTS"))
                    .ignore_then(just(Token::LParen))
                    .ignore_then(base_query.clone())
                    .then_ignore(just(Token::RParen))
                    .map(|inner| Predicate::Exists {
                        inner: Box::new(inner),
                        negated: true,
                    });
                not_exists
                    .or(ident_ci("NOT")
                        .ignore_then(not)
                        .map(|p| Predicate::Not(Box::new(p))))
                    .or(primary)
            });
            let and = not
                .clone()
                .foldl(ident_ci("AND").ignore_then(not).repeated(), |l, r| {
                    Predicate::And(Box::new(l), Box::new(r))
                });
            and.clone()
                .foldl(ident_ci("OR").ignore_then(and).repeated(), |l, r| {
                    Predicate::Or(Box::new(l), Box::new(r))
                })
                .labelled("predicate expression")
        });

        // CASE WHEN <pred> THEN <expr> [WHEN <pred> THEN <expr>]* [ELSE <expr>] END
        // Defined here (inside base_query) so it can reuse `predicate`.
        // Wrapped in `recursive` so that THEN/ELSE can themselves be nested CASE exprs.
        let case_expr = recursive(|case_expr| {
            let then_expr = case_expr.clone().or(expr.clone());

            // Recovery: on any failure inside CASE…END, skip tokens until END
            // (or end of input) and produce a null literal as the fallback.
            let case_recovery = via_parser(
                any()
                    .filter(
                        |t: &Token| !matches!(t, Token::Ident(s) if s.eq_ignore_ascii_case("END")),
                    )
                    .ignored()
                    .repeated()
                    .then_ignore(ident_ci("END").or_not())
                    .to(Expr::Lit(Value::Null)),
            );

            ident_ci("CASE").ignore_then(
                ident_ci("WHEN")
                    .ignore_then(predicate.clone().labelled("CASE predicate"))
                    .then_ignore(ident_ci("THEN"))
                    .then(then_expr.clone().labelled("CASE result"))
                    .repeated()
                    .at_least(1)
                    .collect::<Vec<_>>()
                    .then(
                        ident_ci("ELSE")
                            .ignore_then(then_expr.labelled("CASE default"))
                            .or_not(),
                    )
                    .then_ignore(ident_ci("END"))
                    .map(|(branches, else_)| Expr::Case {
                        branches,
                        else_: else_.map(Box::new),
                    })
                    .recover_with(case_recovery),
            )
        });

        // select item: AGG(item) | path(a, b) | toString(s) | * | case_expr | expr
        // Each item may be followed by an optional `AS <name>` alias.
        // Guard: `AS RETAINED` is NOT consumed here — it belongs to the retained_set
        // modifier parsed at the SELECT level.
        let select_item = recursive(|item| {
            let filter_clause = ident_ci("FILTER")
                .ignore_then(just(Token::LParen))
                .ignore_then(ident_ci("WHERE"))
                .ignore_then(predicate.clone())
                .then_ignore(just(Token::RParen))
                .or_not();

            // COUNT(DISTINCT expr) — must come before the generic agg combinator.
            let count_distinct = ident_ci("COUNT")
                .ignore_then(just(Token::LParen))
                .ignore_then(ident_ci("DISTINCT"))
                .ignore_then(item.clone())
                .then_ignore(just(Token::RParen))
                .then(filter_clause.clone())
                .map(
                    |((arg, _alias), filter): ((SelectItem, Option<String>), Option<Predicate>)| {
                        (
                            SelectItem::Aggregate {
                                func: AggFunc::CountDistinct,
                                arg: Box::new(arg),
                                filter,
                            },
                            None::<String>,
                        )
                    },
                );

            let agg = select! {
                Token::Ident(s) if agg_func(&s).is_some() => agg_func(&s).unwrap(),
            }
            .then_ignore(just(Token::LParen))
            .then(item.clone())
            .then_ignore(just(Token::RParen))
            .then(filter_clause.clone())
            .map(
                |((func, (arg, _alias)), filter): (
                    (AggFunc, (SelectItem, Option<String>)),
                    Option<Predicate>,
                )| {
                    (
                        SelectItem::Aggregate {
                            func,
                            arg: Box::new(arg),
                            filter,
                        },
                        None::<String>,
                    )
                },
            );

            // `PERCENTILE(<arg>, <p>)` — two-arg aggregate. The percentile
            // value may be given as an integer (e.g. 95) or as a float in [0,1]
            // (e.g. 0.95), which is multiplied by 100 and rounded.
            let percentile_item = ident_ci("PERCENTILE")
                .ignore_then(just(Token::LParen))
                .ignore_then(item.clone())
                .then_ignore(just(Token::Comma))
                .then(
                    select! { Token::Int(n) => (n as f64, false) }
                        .or(select! { Token::Float(f) => (f, true) }),
                )
                .then_ignore(just(Token::RParen))
                .validate(
                    |((arg, _alias), (p, is_float)): (
                        (SelectItem, Option<String>),
                        (f64, bool),
                    ),
                     e,
                     emitter| {
                        // Accept either int form (1–100) or fraction form (0.01–1.0 as float).
                        // Integer 1 always means 1st percentile, never 100th.
                        let p_int = if is_float && p > 0.0 && p <= 1.0 {
                            (p * 100.0).round() as i64
                        } else {
                            p as i64
                        };
                        if !(1..=100).contains(&p_int) {
                            emitter.emit(Rich::custom(
                                e.span(),
                                format!(
                                    "PERCENTILE(<arg>, p): p must be an integer between 1 and 100 \
                                     (or a fraction 0.01–1.0), got {p}"
                                ),
                            ));
                        }
                        let clamped = p_int.clamp(1, 100) as u8;
                        (
                            SelectItem::Aggregate {
                                func: AggFunc::Percentile(clamped),
                                arg: Box::new(arg),
                                filter: None,
                            },
                            None::<String>,
                        )
                    },
                );

            let path_operand =
                any_ident()
                    .then(just(Token::Star).or_not())
                    .map(|(mut s, star): (String, _)| {
                        if star.is_some() {
                            s.push('*');
                        }
                        if s.contains('.') || s.contains('*') {
                            PathOperand::Class(s)
                        } else {
                            PathOperand::Alias(s)
                        }
                    });
            let path_item = ident_ci("path")
                .ignore_then(just(Token::LParen))
                .ignore_then(path_operand.clone())
                .then_ignore(just(Token::Comma))
                .then(path_operand)
                .then_ignore(just(Token::RParen))
                .map(|(from, to)| (SelectItem::Path { from, to }, None::<String>));

            let star = just(Token::Star).map(|_| (SelectItem::Star, None::<String>));

            let tostring_item =
                dom_fn("toString").map(|a| (SelectItem::ToString(a), None::<String>));

            // `jsonify(<alias>)` / `jsonify(<alias>, <depth>)` — recursively expand
            // the FROM object into JSON. The depth is validated here (1..=MAX_DEPTH)
            // rather than at plan time so the message can point at the literal.
            let jsonify_item = ident_ci("jsonify")
                .ignore_then(just(Token::LParen))
                .ignore_then(any_ident().labelled("jsonify alias"))
                .then(
                    just(Token::Comma)
                        .ignore_then(select! { Token::Int(n) => n }.labelled("jsonify depth"))
                        .or_not(),
                )
                .then_ignore(just(Token::RParen))
                .validate(|(alias, depth), e, emitter| {
                    let depth = match depth {
                        None => None,
                        Some(d) => {
                            let max = crate::query::jsonify::MAX_DEPTH as i64;
                            if !(1..=max).contains(&d) {
                                emitter.emit(Rich::custom(
                                    e.span(),
                                    format!(
                                        "jsonify(x, depth): depth must be an integer between \
                                         1 and {max}, got {d}"
                                    ),
                                ));
                            }
                            Some(d.clamp(1, max) as u32)
                        }
                    };
                    (SelectItem::Jsonify { alias, depth }, None::<String>)
                });

            // CASE WHEN … THEN … ELSE … END as a select item.
            let case_item = case_expr
                .clone()
                .map(|e| (SelectItem::Expr(Box::new(e)), None::<String>));

            // A bare `@alias` select item that preserves the written alias name as the
            // column header when a non-canonical alias is used (e.g. `@shallowHeapSize`
            // displays as `@shallowHeapSize`, not `@usedHeapSize`).
            let select_attr_item = select! { Token::Ident(p) if p.ends_with('.') => p }
                .or_not()
                .then(select! { Token::At(name) => name })
                // Peek at the next token: if it's an arithmetic op, bail and let
                // expr_item parse the full `@attr + ...` expression instead.
                .then(
                    one_of([
                        Token::Plus,
                        Token::Minus,
                        Token::Star,
                        Token::Divide,
                        Token::Percent,
                    ])
                    .rewind()
                    .or_not(),
                )
                .map(
                    |((prefix, name), next_arith): ((Option<String>, String), _)| {
                        if next_arith.is_some() {
                            return None; // arithmetic follows; hand off to expr_item
                        }
                        let (attr, canonical) = match name.as_str() {
                            "usedHeapSize" => (Attr::UsedHeapSize, "@usedHeapSize"),
                            "shallowHeapSize" => (Attr::UsedHeapSize, "@usedHeapSize"),
                            "shallowSize" => (Attr::UsedHeapSize, "@usedHeapSize"),
                            "retainedHeapSize" => (Attr::RetainedHeapSize, "@retainedHeapSize"),
                            "retainedHeap" => (Attr::RetainedHeapSize, "@retainedHeapSize"),
                            _ => return None,
                        };
                        // Single-segment prefix is just the FROM alias; strip it.
                        let has_hops = prefix
                            .as_deref()
                            .map(|p| p.trim_end_matches('.').contains('.'))
                            .unwrap_or(false);
                        if has_hops {
                            return None; // leave to expr_item for full RefPath handling
                        }
                        let written = format!("@{name}");
                        let auto_alias = if written != canonical {
                            Some(written)
                        } else {
                            None
                        };
                        Some((SelectItem::Attr(attr), auto_alias))
                    },
                )
                .filter_map(|x| x);

            // `expr_item` covers all arithmetic expressions AND bare attrs (folded back).
            let expr_item = expr.clone().map(|e| {
                let item = match e {
                    Expr::Attr(a) => SelectItem::Attr(a),
                    other => SelectItem::Expr(Box::new(other)),
                };
                (item, None::<String>)
            });
            // Window specification: OVER ([PARTITION BY expr, ...] [ORDER BY expr [ASC|DESC], ...])
            let window_order_by_item = expr.clone().then(
                ident_ci("ASC")
                    .to(SortDir::Asc)
                    .or(ident_ci("DESC").to(SortDir::Desc))
                    .or_not()
                    .map(|d| d.unwrap_or(SortDir::Asc)),
            );
            let window_spec = ident_ci("OVER")
                .ignore_then(just(Token::LParen))
                .ignore_then(
                    ident_ci("PARTITION")
                        .ignore_then(ident_ci("BY"))
                        .ignore_then(
                            expr.clone()
                                .separated_by(just(Token::Comma))
                                .at_least(1)
                                .collect::<Vec<_>>(),
                        )
                        .or_not()
                        .map(|v| v.unwrap_or_default()),
                )
                .then(
                    ident_ci("ORDER")
                        .ignore_then(ident_ci("BY"))
                        .ignore_then(
                            window_order_by_item
                                .separated_by(just(Token::Comma))
                                .at_least(1)
                                .collect::<Vec<_>>(),
                        )
                        .or_not()
                        .map(|v| v.unwrap_or_default()),
                )
                .then_ignore(just(Token::RParen))
                .map(|(partition_by, order_by)| WindowSpec {
                    partition_by,
                    order_by,
                });

            // ROW_NUMBER() OVER (...)
            let row_number = ident_ci("ROW_NUMBER")
                .ignore_then(just(Token::LParen))
                .ignore_then(just(Token::RParen))
                .ignore_then(window_spec.clone())
                .map(|over| {
                    (
                        SelectItem::Window {
                            func: WindowFunc::RowNumber,
                            arg: None,
                            over,
                        },
                        None::<String>,
                    )
                });

            // RANK() OVER (...)
            let rank_fn = ident_ci("RANK")
                .ignore_then(just(Token::LParen))
                .ignore_then(just(Token::RParen))
                .ignore_then(window_spec.clone())
                .map(|over| {
                    (
                        SelectItem::Window {
                            func: WindowFunc::Rank,
                            arg: None,
                            over,
                        },
                        None::<String>,
                    )
                });

            // DENSE_RANK() OVER (...)
            let dense_rank = ident_ci("DENSE_RANK")
                .ignore_then(just(Token::LParen))
                .ignore_then(just(Token::RParen))
                .ignore_then(window_spec.clone())
                .map(|over| {
                    (
                        SelectItem::Window {
                            func: WindowFunc::DenseRank,
                            arg: None,
                            over,
                        },
                        None::<String>,
                    )
                });

            // LAG(expr [, offset [, default]]) OVER (...)
            let lag_fn = ident_ci("LAG")
                .ignore_then(just(Token::LParen))
                .ignore_then(expr.clone())
                .then(
                    just(Token::Comma)
                        .ignore_then(
                            just(Token::Minus)
                                .or_not()
                                .then(select! { Token::Int(n) => n })
                                .map(|(neg, n)| if neg.is_some() { n.saturating_neg() } else { n }),
                        )
                        .or_not()
                        .validate(|n_opt, e, emitter| {
                            let n = n_opt.unwrap_or(1);
                            if n < 0 || n > u32::MAX as i64 {
                                emitter.emit(chumsky::error::Rich::custom(
                                    e.span(),
                                    format!(
                                        "LAG/LEAD offset {n} is out of range; \
                                         must be 0..={} (it cannot be negative)",
                                        u32::MAX
                                    ),
                                ));
                                0u32
                            } else {
                                n as u32
                            }
                        }),
                )
                .then(just(Token::Comma).ignore_then(expr.clone()).or_not())
                .then_ignore(just(Token::RParen))
                .then(window_spec.clone())
                .map(|(((arg_expr, offset), default_val), over)| {
                    (
                        SelectItem::Window {
                            func: WindowFunc::Lag {
                                offset,
                                default_val: default_val.map(Box::new),
                            },
                            arg: Some(Box::new(arg_expr)),
                            over,
                        },
                        None::<String>,
                    )
                });

            // LEAD(expr [, offset [, default]]) OVER (...)
            let lead_fn = ident_ci("LEAD")
                .ignore_then(just(Token::LParen))
                .ignore_then(expr.clone())
                .then(
                    just(Token::Comma)
                        .ignore_then(
                            just(Token::Minus)
                                .or_not()
                                .then(select! { Token::Int(n) => n })
                                .map(|(neg, n)| if neg.is_some() { n.saturating_neg() } else { n }),
                        )
                        .or_not()
                        .validate(|n_opt, e, emitter| {
                            let n = n_opt.unwrap_or(1);
                            if n < 0 || n > u32::MAX as i64 {
                                emitter.emit(chumsky::error::Rich::custom(
                                    e.span(),
                                    format!(
                                        "LAG/LEAD offset {n} is out of range; \
                                         must be 0..={} (it cannot be negative)",
                                        u32::MAX
                                    ),
                                ));
                                0u32
                            } else {
                                n as u32
                            }
                        }),
                )
                .then(just(Token::Comma).ignore_then(expr.clone()).or_not())
                .then_ignore(just(Token::RParen))
                .then(window_spec.clone())
                .map(|(((arg_expr, offset), default_val), over)| {
                    (
                        SelectItem::Window {
                            func: WindowFunc::Lead {
                                offset,
                                default_val: default_val.map(Box::new),
                            },
                            arg: Some(Box::new(arg_expr)),
                            over,
                        },
                        None::<String>,
                    )
                });

            // IMPORTANT: `star` must come before `expr_item`.
            // `case_item` before `expr_item` so CASE is not swallowed as a bare field.
            // `select_attr_item` before `expr_item` so alias attr names get column headers.
            // Window functions come before count_distinct/agg to avoid keyword conflicts.
            let base_item = row_number
                .or(rank_fn)
                .or(dense_rank)
                .or(lag_fn)
                .or(lead_fn)
                .or(count_distinct)
                .or(percentile_item)
                .or(agg)
                .or(path_item)
                .or(tostring_item)
                .or(jsonify_item)
                .or(star)
                .or(case_item)
                .or(select_attr_item)
                .or(expr_item);

            // `RETAINED` is only reserved when followed by `SET` (AS RETAINED SET).
            // Allow it as a plain alias: `@retainedHeapSize AS retained` is valid.
            let alias_name = ident_ci("AS").ignore_then(
                select! { Token::Str(s) => s }
                    .or(any_ident().and_is(ident_ci("RETAINED").then(ident_ci("SET")).not())),
            );

            base_item
                .then(alias_name.or_not())
                // Explicit AS alias wins; fall back to the pre-computed alias from
                // select_attr_item (e.g. "@shallowHeapSize" when that alias was written).
                .map(|((item, pre_alias), explicit_alias)| {
                    (item, explicit_alias.map(Some).unwrap_or(pre_alias))
                })
                .labelled("expression")
        });

        // Collect aliased items, then unzip into parallel vecs.
        // Recovery: if a single item fails, skip until the next comma (or end of
        // input) and retry — so `SELECT broken, col2 FROM …` still parses col2.
        let select_list = select_item
            .recover_with(skip_then_retry_until(
                any().ignored(),
                just(Token::Comma).ignored().or(end()),
            ))
            .separated_by(just(Token::Comma))
            .at_least(1)
            .collect::<Vec<_>>()
            .map(|pairs: Vec<(SelectItem, Option<String>)>| {
                let (items, aliases): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
                (items, aliases)
            });

        ident_ci("SELECT")
            .ignore_then(ident_ci("DISTINCT").or_not().map(|d| d.is_some()))
            // Leading `AS RETAINED SET` (MAT also accepts this before the select list).
            .then(retained_set.clone())
            // `OBJECTS` between SELECT head and select list is a no-op projection marker.
            .then_ignore(ident_ci("OBJECTS").or_not())
            .then(select_list)
            // Trailing `AS RETAINED SET` (existing MAT form, kept for compatibility).
            .then(retained_set.clone())
            .then_ignore(ident_ci("FROM"))
            .then({
                // `FROM OBJECTS OF CLASS <name>` — MAT alias for `FROM INSTANCEOF <name>`.
                let objects_of_class = ident_ci("OBJECTS")
                    .ignore_then(ident_ci("OF"))
                    .ignore_then(ident_ci("CLASS"))
                    .ignore_then(
                        any_ident()
                            .then(just(Token::Star).or_not())
                            .map(|(mut name, star): (String, _)| {
                                if star.is_some() {
                                    name.push('*');
                                }
                                (name, false)
                            })
                            .labelled("class name")
                            .or(select! { Token::Str(s) => (s, true) }.labelled("class regex")),
                    )
                    .map(|(class_name, is_regex)| {
                        FromSource::Class(ClassSpec {
                            instanceof: true,
                            class_name,
                            is_regex,
                        })
                    });
                // `FROM OBJECTS <class>` — OBJECTS is a no-op (exact match, no instanceof).
                let objects_noop = ident_ci("OBJECTS").ignore_then(from_source.clone());
                objects_of_class.or(objects_noop).or(from_source)
            })
            // FROM alias: optional bare ident or AS-prefixed ident.
            // `AS alias` is the standard SQL form; bare ident is also accepted for
            // compatibility. `AS` is in RESERVED so must be consumed explicitly here.
            .then(
                ident_ci("AS")
                    .ignore_then(any_ident())
                    .or(any_ident().and_is(reserved_ident().not()))
                    .or_not(),
            )
            // JOIN clauses: (INNER | LEFT (OUTER?)?) JOIN <source> AS alias (cols) ON expr = expr
            .then({
                // RHS source: VALUES inline table, virtual table name, or subquery.
                let join_values_src = just(Token::LParen)
                    .ignore_then(
                        ident_ci("VALUES")
                            .ignore_then(
                                just(Token::LParen)
                                    .ignore_then(
                                        value_lit
                                            .clone()
                                            .separated_by(just(Token::Comma))
                                            .at_least(1)
                                            .collect::<Vec<_>>(),
                                    )
                                    .then_ignore(just(Token::RParen))
                                    .separated_by(just(Token::Comma))
                                    .at_least(1)
                                    .collect::<Vec<_>>(),
                            )
                            .then_ignore(just(Token::RParen))
                            .then_ignore(ident_ci("AS").or_not())
                            .then(any_ident())
                            .then_ignore(just(Token::LParen))
                            .then(
                                any_ident()
                                    .separated_by(just(Token::Comma))
                                    .at_least(1)
                                    .collect::<Vec<_>>(),
                            )
                            .then_ignore(just(Token::RParen))
                            .validate(|((rows, alias), columns), e, emitter| {
                                validate_values_arity(&rows, &columns, &alias, e.span(), emitter);
                                JoinSource::Values {
                                    rows,
                                    alias,
                                    columns,
                                }
                            }),
                    )
                    .or(
                        // Subquery: (SELECT ...) AS alias
                        just(Token::LParen)
                            .ignore_then(base_query.clone())
                            .then_ignore(just(Token::RParen))
                            .then_ignore(ident_ci("AS").or_not())
                            .then(any_ident())
                            .map(|(query, alias)| JoinSource::Subquery {
                                query: Box::new(query),
                                alias,
                            }),
                    )
                    .or(
                        // Virtual table: `__name__ AS alias` (double-underscore
                        // delimited). Strip the `__` delimiters so the stored name
                        // matches `materialise_join_source`'s keys ("classes",
                        // "gc_roots", "threads", …).
                        any_ident()
                            .filter(|s: &String| s.starts_with("__") && s.ends_with("__"))
                            .then_ignore(ident_ci("AS").or_not())
                            .then(any_ident())
                            .map(|(name, alias)| JoinSource::VirtualTable {
                                name: name.trim_matches('_').to_string(),
                                alias,
                            }),
                    );
                // ON condition: expr = expr (equality only for now)
                let join_on = ident_ci("ON")
                    .ignore_then(expr.clone().labelled("JOIN condition"))
                    .then_ignore(just(Token::Eq))
                    .then(expr.clone().labelled("JOIN condition"))
                    .map(|(lhs, rhs)| JoinOn { lhs, rhs });
                // A single JOIN clause: (INNER | LEFT OUTER? | <bare>) JOIN ... ON ...
                // The kind is: LEFT -> Left, everything else -> Inner.
                let join_kind = ident_ci("LEFT")
                    .then_ignore(ident_ci("OUTER").or_not())
                    .to(JoinKind::Left)
                    .or(ident_ci("INNER").to(JoinKind::Inner))
                    .or_not()
                    .map(|k| k.unwrap_or(JoinKind::Inner));
                let one_join = join_kind
                    .then_ignore(ident_ci("JOIN"))
                    .then(join_values_src)
                    .then(join_on)
                    .map(|((kind, source), on)| JoinClause { kind, source, on });
                one_join.repeated().collect::<Vec<_>>()
            })
            .then({
                // Recovery: on WHERE predicate failure, skip tokens until the
                // next clause keyword (GROUP, HAVING, ORDER, …) or end of input.
                let where_recovery = via_parser(
                    any()
                        .filter(|t: &Token| !is_clause_keyword(t))
                        .ignored()
                        .repeated()
                        .to(Predicate::Bool(true)),
                );
                ident_ci("WHERE")
                    .ignore_then(
                        predicate
                            .clone()
                            .labelled("WHERE predicate")
                            .recover_with(where_recovery),
                    )
                    .or_not()
            })
            // GROUP BY <expr> [, <expr>]*
            .then(
                ident_ci("GROUP")
                    .ignore_then(ident_ci("BY"))
                    .ignore_then(
                        case_expr
                            .clone()
                            .or(expr.clone())
                            .labelled("GROUP BY expression")
                            .recover_with(skip_then_retry_until(
                                any().ignored(),
                                just(Token::Comma).ignored().or(end()),
                            ))
                            .separated_by(just(Token::Comma))
                            .at_least(1)
                            .collect::<Vec<_>>(),
                    )
                    .or_not()
                    .map(|v| v.unwrap_or_default()),
            )
            // HAVING <predicate>
            .then({
                let having_recovery = via_parser(
                    any()
                        .filter(|t: &Token| !is_clause_keyword(t))
                        .ignored()
                        .repeated()
                        .to(Predicate::Bool(true)),
                );
                ident_ci("HAVING")
                    .ignore_then(
                        predicate
                            .clone()
                            .labelled("HAVING predicate")
                            .recover_with(having_recovery),
                    )
                    .or_not()
            })
            .then(
                ident_ci("ORDER")
                    .ignore_then(ident_ci("BY"))
                    .ignore_then(
                        expr.clone()
                            .labelled("ORDER BY expression")
                            .then(
                                ident_ci("ASC")
                                    .to(SortDir::Asc)
                                    .or(ident_ci("DESC").to(SortDir::Desc))
                                    .or_not()
                                    .map(|d| d.unwrap_or(SortDir::Asc)),
                            )
                            .recover_with(skip_then_retry_until(
                                any().ignored(),
                                just(Token::Comma).ignored().or(end()),
                            ))
                            .separated_by(just(Token::Comma))
                            .at_least(1)
                            .collect::<Vec<_>>(),
                    )
                    .map(|keys| OrderBy { keys })
                    .or_not(),
            )
            .then(
                ident_ci("LIMIT")
                    .ignore_then(
                        select! { Token::Int(n) if n >= 0 => n as u64 }.labelled("LIMIT count"),
                    )
                    .or_not(),
            )
            .then(
                ident_ci("OFFSET")
                    .ignore_then(
                        select! { Token::Int(n) if n >= 0 => n as u64 }.labelled("OFFSET count"),
                    )
                    .or_not(),
            )
            .validate(
                |(
                    (
                        (
                            (
                                (
                                    (
                                        (
                                            (
                                                (
                                                    (
                                                        (
                                                            (distinct, leading_retained),
                                                            (select, select_aliases),
                                                        ),
                                                        trailing_retained,
                                                    ),
                                                    from,
                                                ),
                                                alias,
                                            ),
                                            joins,
                                        ),
                                        where_,
                                    ),
                                    group_by,
                                ),
                                having,
                            ),
                            order_by,
                        ),
                        limit,
                    ),
                    offset,
                ),
                 e,
                 emitter| {
                    let mut q = Query {
                        ctes: vec![],
                        distinct,
                        select,
                        select_aliases,
                        retained_set: leading_retained || trailing_retained,
                        from,
                        alias,
                        joins,
                        where_,
                        order_by,
                        limit,
                        offset,
                        union_branches: Vec::new(),
                        union_all: false,
                        union_limit: None,
                        union_order_by: None,
                        from_refs: Vec::new(),
                        group_by,
                        having,
                        intersect_branches: Vec::new(),
                        except_branches: Vec::new(),
                    };
                    resolve_positional_order_by(&mut q);
                    // Remember which fields were written `<alias>.<field>`: the
                    // JOIN lift needs it once normalization has stripped the alias.
                    // (Also used to tell `i.name` from a SELECT alias `name` in text promotion.)
                    q.from_refs = crate::query::join_lift::collect_from_refs(&q);
                    // Window / ORDER BY keys that are not (unambiguously) output
                    // columns become hidden trailing select items, so every
                    // engine evaluates them where the object data exists.
                    if let Err(msg) = check_window_keys_are_output(&q) {
                        emitter.emit(Rich::custom(e.span(), msg));
                    }
                    infer_object_alias(&mut q);
                    hoist_hidden_keys(&mut q);
                    // Now the alias is known, rewrite dotted `Field`s into N-hop
                    // `RefPath`s (a single segment after alias-strip stays a Field).
                    normalize_query_ref_paths(&mut q);
                    hoist_vtable_join_keys(&mut q);
                    // BUG-4: allow same-SELECT alias reuse in later expression columns,
                    // e.g. `SELECT @retainedHeapSize AS ret, ret / 1024 AS kb ...`.
                    rewrite_same_select_alias_exprs(&mut q);
                    unpromote_vtable_strings(&mut q);
                    q
                },
            )
    });

    // Top level: a base query, then a flat `UNION`-separated tail folded into the
    // head's `union_branches`. Tail branches keep empty `union_branches` (the
    // list is flat, left-associative concatenation with UNION ALL semantics).
    //
    // A UNION branch may be bare (`UNION SELECT ...`) or parenthesized
    // (`UNION (SELECT ...)`, MAT's canonical form). Parens around a branch are
    // cosmetic; unwrap to the same `Query`. The `(` here sits at the top-level
    // UNION-branch position (before any SELECT), so it is unambiguous with the
    // FROM-subquery paren, which only follows `SELECT ... FROM`.
    let paren_branch = just(Token::LParen)
        .ignore_then(base_query.clone())
        .then_ignore(just(Token::RParen))
        .map(|q| (q, true)); // (branch, parenthesized?)
    let union_branch = paren_branch.or(base_query.clone().map(|q| (q, false)));
    // Optional trailing top-level LIMIT combinator, reused from the single-query
    // path (same `LIMIT <non-negative int>` shape). This only becomes reachable
    // AFTER a parenthesized last branch — a bare last branch's own `base_query`
    // greedily swallows any trailing LIMIT into that branch's `limit`, so the
    // top-level LIMIT here never fires for the bare form. We recover the bare-
    // form union-wide binding below by lifting the last branch's swallowed LIMIT.
    let trailing_limit = ident_ci("LIMIT")
        .ignore_then(select! { Token::Int(n) if n >= 0 => n as u64 }.labelled("LIMIT count"))
        .or_not();
    // INTERSECT and EXCEPT tails: a bare `SELECT ...` branch (no parenthesized
    // form needed — unlike UNION, INTERSECT/EXCEPT do not have a trailing LIMIT).
    let set_branch = just(Token::LParen)
        .ignore_then(base_query.clone())
        .then_ignore(just(Token::RParen))
        .or(base_query.clone());
    let intersect_tail = ident_ci("INTERSECT")
        .ignore_then(set_branch.clone())
        .repeated()
        .collect::<Vec<Query>>();
    let except_tail = ident_ci("EXCEPT")
        .ignore_then(set_branch)
        .repeated()
        .collect::<Vec<Query>>();
    // Trailing `ORDER BY` / `OFFSET` after a parenthesised last branch bind to the
    // whole combined result (a bare last branch swallows them itself; see below).
    let trailing_order = ident_ci("ORDER")
        .ignore_then(ident_ci("BY"))
        .ignore_then(
            expr.clone()
                .labelled("ORDER BY expression")
                .then(
                    ident_ci("ASC")
                        .to(SortDir::Asc)
                        .or(ident_ci("DESC").to(SortDir::Desc))
                        .or_not()
                        .map(|d| d.unwrap_or(SortDir::Asc)),
                )
                .separated_by(just(Token::Comma))
                .at_least(1)
                .collect::<Vec<_>>(),
        )
        .map(|keys| OrderBy { keys })
        .or_not();
    let trailing_offset = ident_ci("OFFSET")
        .ignore_then(select! { Token::Int(n) if n >= 0 => n as u64 }.labelled("OFFSET count"))
        .or_not();
    // The head itself may be parenthesised: `(SELECT ...) UNION (SELECT ...)`.
    let head_query = just(Token::LParen)
        .ignore_then(base_query.clone())
        .then_ignore(just(Token::RParen))
        .or(base_query.clone());
    // UNION (ALL)? branch: `UNION ALL` keeps duplicates, plain `UNION` deduplicates.
    let union_with_all = ident_ci("UNION")
        .ignore_then(ident_ci("ALL").or_not().map(|a| a.is_some()))
        .then(union_branch)
        .map(|(is_all, (q, paren))| (q, paren, is_all));
    head_query
        .then(union_with_all.repeated().collect::<Vec<_>>())
        .then(intersect_tail)
        .then(except_tail)
        .then(trailing_order)
        .then(trailing_limit)
        .then(trailing_offset)
        .then_ignore(end())
        .validate(
            |(
                (((((mut head, union_tail), intersects), excepts), trailing_ob), trailing),
                trailing_off,
            ): (
                (
                    (
                        (((Query, Vec<(Query, bool, bool)>), Vec<Query>), Vec<Query>),
                        Option<OrderBy>,
                    ),
                    Option<u64>,
                ),
                Option<u64>,
            ),
             e,
             emitter| {
                // A trailing ORDER BY after the last branch orders the whole
                // concatenated result; with no UNION it is the query's own.
                let has_union = !union_tail.is_empty();
                if let Some(ob) = trailing_ob {
                    if has_union {
                        head.union_order_by = Some(ob);
                    } else {
                        head.order_by = Some(ob);
                    }
                }
                if let Some(o) = trailing_off {
                    head.offset = Some(o);
                }
                // DECISION (MAT gap #6): a trailing `LIMIT n` after a UNION binds
                // UNION-WIDE (applied to the whole concatenated result), matching
                // Eclipse MAT — NOT to a single branch. Two forms reach here:
                //   • parenthesized last branch `... UNION (SELECT ...) LIMIT n`:
                //     the `LIMIT n` sits at the top level and is captured in
                //     `trailing` directly.
                //   • bare last branch `... UNION SELECT ... LIMIT n`: the last
                //     branch's own `base_query` greedily absorbed the `LIMIT n`
                //     into the last branch's `limit`, so `trailing` is None. We
                //     LIFT that swallowed LIMIT up to the union level so the bare
                //     form matches MAT too. A LIMIT written INSIDE a branch's own
                //     parens is a genuine per-branch limit and is left untouched
                //     (we only lift when the last branch was NOT parenthesized).
                let last_was_paren = union_tail.last().map(|(_, p, _)| *p).unwrap_or(false);
                // `A UNION ALL B UNION C` is `(A UNION ALL B) UNION C`: each branch
                // remembers the operator in front of it (`Query::union_all` of a
                // branch); the head flag means "every operator is ALL".
                head.union_all =
                    !union_tail.is_empty() && union_tail.iter().all(|(_, _, is_all)| *is_all);
                head.union_branches = union_tail
                    .into_iter()
                    .map(|(mut q, _, is_all)| {
                        q.union_all = is_all;
                        q
                    })
                    .collect();
                if !head.union_branches.is_empty() {
                    if let Some(n) = trailing {
                        head.union_limit = Some(n);
                    } else if !last_was_paren {
                        // Bare-form: lift the last branch's swallowed LIMIT and ORDER BY
                        // to the head so they apply to the whole UNION result, not just
                        // the final branch. (Only lift when the last branch is not
                        // parenthesized — an ORDER BY inside parens is branch-local.)
                        if let Some(last) = head.union_branches.last_mut() {
                            if let Some(n) = last.limit.take() {
                                head.union_limit = Some(n);
                            }
                            if last.order_by.is_some() {
                                head.union_order_by = last.order_by.take();
                            }
                            // An OFFSET swallowed together with the LIMIT binds
                            // union-wide too (it would otherwise skip rows of the
                            // last branch only).
                            if let Some(o) = last.offset.take() {
                                head.offset = Some(o);
                            }
                        }
                    }
                }
                // A trailing `LIMIT n` that follows an OFFSET (`... OFFSET 1 LIMIT 2`)
                // is not absorbed by the base query; without a UNION it used to be
                // dropped silently, returning every row.
                if head.union_branches.is_empty() {
                    if let Some(n) = trailing {
                        head.limit = Some(n);
                    }
                }
                // INTERSECT and EXCEPT: validate that they are not mixed in the
                // same chain (without subquery parentheses).
                if !intersects.is_empty() && !excepts.is_empty() {
                    emitter.emit(Rich::custom(
                        e.span(),
                        "cannot mix INTERSECT and EXCEPT in one chain without subquery \
                         parentheses — wrap one side in a subquery: \
                         (SELECT ... INTERSECT ...) EXCEPT ...",
                    ));
                }
                head.intersect_branches = intersects;
                head.except_branches = excepts;
                // Lift a trailing LIMIT/OFFSET/ORDER BY swallowed by the last
                // INTERSECT/EXCEPT branch up to the head, so it binds to the whole
                // set-op result (not the last branch). The bare `base_query` in the
                // INTERSECT/EXCEPT tail greedily absorbs a trailing `LIMIT n` /
                // `OFFSET n` / `ORDER BY`, which for a set operation must apply to
                // the final combined result instead. (INTERSECT/EXCEPT branches have
                // no parenthesized form, so any swallowed LIMIT is always trailing.)
                if head.union_branches.is_empty() {
                    let last_branch = if !head.except_branches.is_empty() {
                        head.except_branches.last_mut()
                    } else {
                        head.intersect_branches.last_mut()
                    };
                    if let Some(last) = last_branch {
                        if let Some(n) = last.limit.take() {
                            head.limit = Some(n);
                        }
                        if let Some(o) = last.offset.take() {
                            head.offset = Some(o);
                        }
                        if last.order_by.is_some() {
                            head.order_by = last.order_by.take();
                        }
                    }
                }
                head
            },
        )
}

/// `VALUES` tuples must all have as many entries as the `AS alias(col, ..)` list
/// declares columns; a mismatch used to be accepted and filled with NULLs.
fn validate_values_arity<'a>(
    rows: &[Vec<Value>],
    columns: &[String],
    alias: &str,
    span: SimpleSpan,
    emitter: &mut chumsky::input::Emitter<Rich<'a, Token>>,
) {
    for (i, r) in rows.iter().enumerate() {
        if r.len() != columns.len() {
            emitter.emit(Rich::custom(
                span,
                format!(
                    "VALUES row {} has {} value(s) but `{}` declares {} column(s) ({}); \
                     every tuple must match the column list",
                    i + 1,
                    r.len(),
                    alias,
                    columns.len(),
                    columns.join(", ")
                ),
            ));
            return;
        }
    }
}

/// Name prefix of a hidden key column (never part of a query's visible result).
pub(crate) const HIDDEN_KEY_PREFIX: &str = "__hk";

/// Head hop standing for "the FROM object itself" in a path built before the alias is known.
pub(crate) const SELF_HOP: &str = "\u{1}self";

/// True for the alias of a hidden key column added by [`hoist_hidden_keys`].
pub(crate) fn is_hidden_key(name: &str) -> bool {
    name.strip_prefix(HIDDEN_KEY_PREFIX)
        .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
}

/// `ORDER BY 2 DESC`: a 1-based column position names that SELECT item. The
/// literal used to be an (ignored) constant sort key.
fn resolve_positional_order_by(q: &mut Query) {
    let Some(ob) = q.order_by.as_mut() else {
        return;
    };
    for (key, _) in ob.keys.iter_mut() {
        let Expr::Lit(crate::query::ast::Value::Int(n)) = key else {
            continue;
        };
        if *n < 1 || *n as usize > q.select.len() {
            continue;
        }
        let i = *n as usize - 1;
        if let Some(Some(alias)) = q.select_aliases.get(i) {
            *key = Expr::Attr(Attr::Field(alias.clone()));
        } else if let Some(e) = select_item_as_alias_expr(&q.select[i]) {
            *key = e;
        }
    }
}

/// `SELECT DISTINCT` and `SELECT *` queries cannot carry the hidden key columns
/// [`hoist_hidden_keys`] adds (they would change the DISTINCT row identity /
/// clash with the `*` expansion), so a window key there must already be an
/// output column; otherwise the ranking silently degraded to "all rows tie".
fn check_window_keys_are_output(q: &Query) -> Result<(), String> {
    use crate::query::ast::FromSource;
    let has_star = q.select.iter().any(|s| matches!(s, SelectItem::Star));
    if !(q.distinct || has_star)
        || !q.group_by.is_empty()
        || !q.joins.is_empty()
        || !matches!(
            q.from,
            FromSource::Class(_) | FromSource::Object { .. } | FromSource::Entries { .. }
        )
        || q.select
            .iter()
            .any(|s| matches!(s, SelectItem::Aggregate { .. }))
    {
        return Ok(());
    }
    let aliases: Vec<&str> = q
        .select_aliases
        .iter()
        .flatten()
        .map(|s| s.as_str())
        .collect();
    let is_output = |e: &Expr| match e {
        Expr::Lit(_) => true,
        Expr::Attr(Attr::Field(n)) if aliases.contains(&n.as_str()) => true,
        Expr::Attr(a) => q
            .select
            .iter()
            .any(|s| matches!(s, SelectItem::Attr(x) if x == a)),
        other => q
            .select
            .iter()
            .any(|s| matches!(s, SelectItem::Expr(x) if **x == *other)),
    };
    for item in &q.select {
        if let SelectItem::Window { arg, over, .. } = item {
            let keys = arg
                .iter()
                .map(|a| &**a)
                .chain(over.partition_by.iter())
                .chain(over.order_by.iter().map(|(e, _)| e));
            for k in keys {
                if !is_output(k) {
                    return Err(format!(
                        "a window function key must be one of the selected columns when the \
                         query uses {} (add it to the SELECT list, or drop {})",
                        if q.distinct {
                            "SELECT DISTINCT"
                        } else {
                            "SELECT *"
                        },
                        if q.distinct { "DISTINCT" } else { "*" },
                    ));
                }
            }
        }
    }
    Ok(())
}

/// `SELECT DISTINCT` cannot carry hidden key columns, so a window key written as
/// the FROM object's field (`i.price`) that is also selected is renamed to the
/// output column that holds it (`price`); the window resolves keys by column name.
fn rebind_window_keys_to_outputs(q: &mut Query) {
    let from_alias = q.alias.clone();
    let outputs: Vec<Attr> = q
        .select
        .iter()
        .filter_map(|s| match s {
            SelectItem::Attr(a) => Some(a.clone()),
            _ => None,
        })
        .collect();
    let rebind = |e: &mut Expr| {
        let Expr::Attr(a) = e else { return };
        if !outputs.contains(a) {
            return;
        }
        if let Attr::Field(f) = a {
            if let Some(bare) = from_alias
                .as_deref()
                .and_then(|al| f.strip_prefix(al))
                .and_then(|r| r.strip_prefix('.'))
            {
                if !bare.contains('.') {
                    *e = Expr::Attr(Attr::Field(bare.to_string()));
                }
            }
        }
    };
    for item in q.select.iter_mut() {
        if let SelectItem::Window { arg, over, .. } = item {
            if let Some(a) = arg {
                rebind(a);
            }
            for e in over.partition_by.iter_mut() {
                rebind(e);
            }
            for (e, _) in over.order_by.iter_mut() {
                rebind(e);
            }
        }
    }
}

/// Make every key a later stage needs a real column of the heap scan.
///
/// A window's `PARTITION BY` / `ORDER BY` keys and `LAG`/`LEAD` argument are
/// resolved against the query's output columns by name. A key that is not an
/// output column (`ROW_NUMBER() OVER (ORDER BY i.price)` with only `i.qty`
/// selected), or whose name an output alias shadows (`SELECT i.price AS qty ..
/// ORDER BY i.qty`), used to be silently dropped, and the ranking degraded to
/// "all rows tie". Each such key is appended as a hidden select item
/// `__hkN` (and the key rewritten to name it), which every execution path
/// (scan, cached, escalated/late) already carries through prune, sort and
/// LIMIT like any column; `collapse_union_results` removes it from the output.
///
/// Must run BEFORE ref-path normalization: the raw key still says whether it
/// was written `i.qty` (the FROM object's field) or bare `qty` (a SELECT alias).
fn hoist_hidden_keys(q: &mut Query) {
    use crate::query::ast::FromSource;
    if q.distinct
        || q.retained_set
        || !q.group_by.is_empty()
        || !q.joins.is_empty()
        || !matches!(
            q.from,
            FromSource::Class(_) | FromSource::Object { .. } | FromSource::Entries { .. }
        )
        || q.select.iter().any(|s| {
            matches!(
                s,
                SelectItem::Aggregate { .. }
                    | SelectItem::Star
                    | SelectItem::Path { .. }
                    | SelectItem::Jsonify { .. }
            )
        })
    {
        if q.distinct {
            rebind_window_keys_to_outputs(q);
        }
        return;
    }
    let has_window = q
        .select
        .iter()
        .any(|s| matches!(s, SelectItem::Window { .. }));
    if q.select_aliases.len() < q.select.len() {
        q.select_aliases.resize(q.select.len(), None);
    }
    let aliases: std::collections::HashSet<String> =
        q.select_aliases.iter().flatten().cloned().collect();
    let mut hidden: Vec<Expr> = Vec::new();
    let hoist = |e: &mut Expr, hidden: &mut Vec<Expr>| {
        match e {
            // A SELECT alias reference is resolved by the alias rewrite later.
            Expr::Attr(Attr::Field(n)) if aliases.contains(n.as_str()) => return,
            Expr::Lit(_) => return,
            _ => {}
        }
        let idx = match hidden.iter().position(|h| *h == *e) {
            Some(i) => i,
            None => {
                hidden.push(e.clone());
                hidden.len() - 1
            }
        };
        *e = Expr::Attr(Attr::Field(format!("{HIDDEN_KEY_PREFIX}{idx}")));
    };
    if has_window {
        for item in q.select.iter_mut() {
            if let SelectItem::Window { arg, over, .. } = item {
                // Only a bare attribute argument: LAG/LEAD reject any other
                // expression at plan time (kept as that error).
                if let Some(a) = arg {
                    if matches!(**a, Expr::Attr(_)) {
                        hoist(a, &mut hidden);
                    }
                }
                for e in over.partition_by.iter_mut() {
                    hoist(e, &mut hidden);
                }
                for (e, _) in over.order_by.iter_mut() {
                    hoist(e, &mut hidden);
                }
            }
        }
    }
    // `ORDER BY i.qty` while `qty` is also the alias of another column.
    if let (Some(ob), Some(from_alias)) = (q.order_by.as_mut(), q.alias.as_deref()) {
        for (key, _) in ob.keys.iter_mut() {
            let Expr::Attr(Attr::Field(name)) = key else {
                continue;
            };
            let Some(field) = name.strip_prefix(&format!("{from_alias}.")) else {
                continue;
            };
            if field.contains('.') || !aliases.contains(field) {
                continue;
            }
            // Same field projected under its own name: not a collision.
            let shadowed = q.select.iter().zip(&q.select_aliases).any(|(it, al)| {
                al.as_deref() == Some(field)
                    && !matches!(it, SelectItem::Attr(Attr::Field(f)) if f == name || f == field)
            });
            if shadowed {
                hoist(key, &mut hidden);
            }
        }
    }
    for (i, e) in hidden.into_iter().enumerate() {
        q.select.push(match e {
            Expr::Attr(a) => SelectItem::Attr(a),
            other => SelectItem::Expr(Box::new(other)),
        });
        q.select_aliases
            .push(Some(format!("{HIDDEN_KEY_PREFIX}{i}")));
    }
}

// ---------------------------------------------------------------------------
// Late-term wrapping
// ---------------------------------------------------------------------------

/// An expression that yields text: a string literal, a text function or method, a COALESCE with a
/// textual argument. A String field compared with one is compared as text.
fn expr_is_textual(e: &Expr) -> bool {
    match e {
        Expr::Lit(Value::Str(_)) => true,
        Expr::Method { name, .. } => {
            TEXT_FNS.iter().any(|m| m.eq_ignore_ascii_case(name))
                && !matches!(
                    name.to_ascii_lowercase().as_str(),
                    "length" | "strlen" | "contains" | "equals" | "startswith" | "endswith"
                )
                || name.eq_ignore_ascii_case("concat")
        }
        Expr::Coalesce(args) => args.iter().any(expr_is_textual),
        _ => false,
    }
}

const WRAP_COL_PREFIX: &str = "__wl";

thread_local! {
    /// Set while promoting the body of an `IN` / `EXISTS` subquery: its shape (one identity
    /// column) cannot be wrapped into a `FROM (subquery)`.
    static NO_WRAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// Set by `tp_expr` when it offered a text reading next to a plain field (`CONCAT`), so the
    /// following `wrap_late_mixes` materialises both readings as inner-scan columns.
    static TEXT_WRAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

const TEXT_FNS: &[&str] = &[
    "lower",
    "upper",
    "trim",
    "ltrim",
    "rtrim",
    "length",
    "strlen",
    "substr",
    "substring",
    "replace",
    "startsWith",
    "endsWith",
    "contains",
    "equals",
];

/// `i.name.upper()` / `LENGTH(i.name)` over a class scan: the receiver is a reference
/// field, so the function works on the text of the String it points to.
fn tp_expr(e: &mut Expr, skip: &dyn Fn(&str) -> bool) {
    // `i.next.getObjectId()`, `.getClazz()`, `.toString()`, ...: a getter on a reference path is the
    // attribute of the object the path reaches (it answered for the FROM object itself).
    if let Expr::Method {
        receiver,
        name,
        args,
    } = e
    {
        if args.is_empty() {
            let tail = match name.as_str() {
                "getObjectId" => Some(Attr::ObjectId),
                "getObjectAddress" => Some(Attr::ObjectAddress),
                "getUsedHeapSize" => Some(Attr::UsedHeapSize),
                "getRetainedHeapSize" => Some(Attr::RetainedHeapSize),
                "getClazz" => Some(Attr::ClassOf),
                _ => None,
            };
            let hops: Option<Vec<String>> = match receiver.as_ref() {
                Expr::Attr(Attr::Field(n)) if !skip(n) => Some(vec![n.clone()]),
                Expr::Attr(Attr::RefPath { hops, tail, role })
                    if *role != RefRole::ForeignHead && !hops.first().is_some_and(|h| skip(h)) =>
                {
                    match tail.as_ref() {
                        Attr::Field(t) => {
                            let mut h = hops.clone();
                            h.push(t.clone());
                            Some(h)
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            if let (Some(t), Some(h)) = (tail, hops) {
                *e = Expr::Attr(Attr::RefPath {
                    hops: h,
                    tail: Box::new(t),
                    role: RefRole::ProjectionOnly,
                });
                return;
            }
        }
    }
    match e {
        Expr::Attr(_) | Expr::Lit(_) | Expr::Aggregate { .. } => {}
        Expr::Binary { lhs, rhs, .. } => {
            tp_expr(lhs, skip);
            tp_expr(rhs, skip);
        }
        Expr::NullIf { lhs, rhs } => {
            tp_expr(lhs, skip);
            tp_expr(rhs, skip);
            // `NULLIF(i.name, "x")` compares the String's text, like `i.name = "x"`.
            let promote = |e: &mut Expr| {
                if let Expr::Attr(Attr::Field(n)) = e {
                    if !skip(n) {
                        let n = n.clone();
                        *e = Expr::Attr(Attr::RefPath {
                            hops: vec![n.clone()],
                            tail: Box::new(Attr::ToString(n)),
                            role: RefRole::ProjectionOnly,
                        });
                    }
                }
            };
            if matches!(rhs.as_ref(), Expr::Lit(crate::query::ast::Value::Str(_))) {
                promote(lhs);
            }
            if matches!(lhs.as_ref(), Expr::Lit(crate::query::ast::Value::Str(_))) {
                promote(rhs);
            }
        }
        Expr::Unary { arg, .. } => tp_expr(arg, skip),
        Expr::Cast { expr, .. } => tp_expr(expr, skip),
        Expr::Coalesce(args) => args.iter_mut().for_each(|a| tp_expr(a, skip)),
        Expr::Case { branches, else_ } => {
            for (p, x) in branches.iter_mut() {
                tp_pred(p, skip);
                tp_expr(x, skip);
            }
            if let Some(x) = else_ {
                tp_expr(x, skip);
            }
        }
        Expr::Method {
            receiver,
            name,
            args,
        } => {
            tp_expr(receiver, skip);
            args.iter_mut().for_each(|a| tp_expr(a, skip));
            // `CONCAT(i.name, "!")`: a plain field may be a String reference or a number.
            // Offer both readings, text first: COALESCE(text of the String, the field).
            if name.eq_ignore_ascii_case("concat") {
                let mut hit = false;
                let mut both = |e: &mut Expr| {
                    let Expr::Attr(a) = e else { return };
                    let text = match a {
                        Attr::Field(n) if !skip(n) => Some(Attr::RefPath {
                            hops: vec![n.clone()],
                            tail: Box::new(Attr::ToString(n.clone())),
                            role: RefRole::ProjectionOnly,
                        }),
                        Attr::RefPath { hops, tail, role }
                            if *role != RefRole::ForeignHead
                                && !hops.first().is_some_and(|h| skip(h))
                                && matches!(tail.as_ref(), Attr::Field(_)) =>
                        {
                            let Attr::Field(t) = tail.as_ref() else {
                                return;
                            };
                            let mut h = hops.clone();
                            h.push(t.clone());
                            Some(Attr::RefPath {
                                hops: h,
                                tail: Box::new(Attr::ToString(t.clone())),
                                role: RefRole::ProjectionOnly,
                            })
                        }
                        _ => None,
                    };
                    if let Some(t) = text {
                        let raw = Expr::Attr(a.clone());
                        *e = Expr::Coalesce(vec![Expr::Attr(t), raw]);
                        hit = true;
                    }
                };
                both(receiver);
                args.iter_mut().for_each(&mut both);
                if hit {
                    TEXT_WRAP.with(|f| f.set(true));
                }
            }
            if TEXT_FNS.iter().any(|m| m.eq_ignore_ascii_case(name)) {
                // `UPPER(COALESCE(i.name, "x"))`: the String fields among the arguments.
                if let Expr::Coalesce(cargs) = receiver.as_mut() {
                    for a in cargs.iter_mut() {
                        if let Expr::Attr(Attr::Field(n)) = a {
                            if !skip(n) {
                                let n = n.clone();
                                *a = Expr::Attr(Attr::RefPath {
                                    hops: vec![n.clone()],
                                    tail: Box::new(Attr::ToString(n)),
                                    role: RefRole::ProjectionOnly,
                                });
                            }
                        }
                    }
                }
                match receiver.as_mut() {
                    Expr::Attr(Attr::Field(n)) if !skip(n) => {
                        let n = n.clone();
                        **receiver = Expr::Attr(Attr::RefPath {
                            hops: vec![n.clone()],
                            tail: Box::new(Attr::ToString(n)),
                            role: RefRole::ProjectionOnly,
                        });
                    }
                    // `UPPER(i.next.name)`: a path that ends in a String field.
                    Expr::Attr(Attr::RefPath { hops, tail, role })
                        if *role != RefRole::ForeignHead
                            && !hops.first().is_some_and(|h| skip(h)) =>
                    {
                        if let Attr::Field(t) = tail.as_ref() {
                            let t = t.clone();
                            hops.push(t.clone());
                            **tail = Attr::ToString(t);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn tp_pred(p: &mut Predicate, skip: &dyn Fn(&str) -> bool) {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            tp_pred(a, skip);
            tp_pred(b, skip);
        }
        Predicate::Not(a) => tp_pred(a, skip),
        Predicate::Compare { lhs, rhs, op } => {
            tp_expr(lhs, skip);
            tp_expr(rhs, skip);
            // `i.name = i.grp`: two plain fields, either of which may be a String reference:
            // both readings are offered, text first (a number stays a number).
            if matches!(op, CompareOp::Eq | CompareOp::Ne) {
                let plain = |e: &Expr| matches!(e, Expr::Attr(Attr::Field(n)) if !skip(n));
                if plain(lhs) && plain(rhs) {
                    for e in [&mut *lhs, &mut *rhs] {
                        let Expr::Attr(a) = e else { continue };
                        let text = match a {
                            Attr::Field(n) => Attr::RefPath {
                                hops: vec![n.clone()],
                                tail: Box::new(Attr::ToString(n.clone())),
                                role: RefRole::ProjectionOnly,
                            },
                            Attr::RefPath { hops, tail, .. } => {
                                let Attr::Field(t) = tail.as_ref() else {
                                    continue;
                                };
                                let mut h = hops.clone();
                                h.push(t.clone());
                                Attr::RefPath {
                                    hops: h,
                                    tail: Box::new(Attr::ToString(t.clone())),
                                    role: RefRole::ProjectionOnly,
                                }
                            }
                            _ => continue,
                        };
                        let raw = Expr::Attr(a.clone());
                        *e = Expr::Coalesce(vec![Expr::Attr(text), raw]);
                    }
                    TEXT_WRAP.with(|c| c.set(true));
                }
            }
        }
        _ => {}
    }
}

fn tp_item(it: &mut SelectItem, skip: &dyn Fn(&str) -> bool) {
    match it {
        SelectItem::Expr(e) => tp_expr(e, skip),
        SelectItem::Aggregate { arg, filter, .. } => {
            tp_item(arg, skip);
            if let Some(f) = filter {
                tp_pred(f, skip);
                if promote_filter_text(f, skip) {
                    TEXT_WRAP.with(|c| c.set(true));
                }
            }
        }
        SelectItem::Window { arg, over, .. } => {
            if let Some(a) = arg {
                tp_expr(a, skip);
            }
            over.partition_by.iter_mut().for_each(|e| tp_expr(e, skip));
            over.order_by.iter_mut().for_each(|(e, _)| tp_expr(e, skip));
        }
        _ => {}
    }
}

pub(crate) fn promote_text_receivers(q: &mut Query) {
    use crate::query::ast::{FromSource, JoinSource};
    // Names of the columns a `FROM (subquery)` / CTE exposes as a plain instance field of its
    // class (`SELECT i.name AS n` -> `n`): a text function or path over such a column is
    // answered by the inner scan, which still has the field.
    let mut plain_cols: Vec<String> = Vec::new();
    if let FromSource::Subquery(inner) = &q.from {
        let simple = q.joins.is_empty()
            && inner.group_by.is_empty()
            && inner.union_branches.is_empty()
            && inner.intersect_branches.is_empty()
            && inner.except_branches.is_empty()
            && matches!(inner.from, FromSource::Class(_))
            && inner
                .select
                .iter()
                .all(|s| matches!(s, SelectItem::Attr(_) | SelectItem::Expr(_)));
        if simple {
            for (i, it) in inner.select.iter().enumerate() {
                if let SelectItem::Attr(Attr::Field(f)) = it {
                    let name = inner
                        .select_aliases
                        .get(i)
                        .and_then(|a| a.clone())
                        .unwrap_or_else(|| f.clone());
                    plain_cols.push(name);
                }
            }
        }
    }
    let class_scan = matches!(q.from, FromSource::Class(_));
    if class_scan || !plain_cols.is_empty() {
        let aliases: std::collections::HashSet<String> =
            q.select_aliases.iter().flatten().cloned().collect();
        let from_alias = q.alias.clone();
        // Columns of JOIN sources (`UPPER(tag)` over a VALUES column is not a heap field).
        let mut join_cols: std::collections::HashSet<String> = std::collections::HashSet::new();
        for j in &q.joins {
            match &j.source {
                JoinSource::Values { columns, .. } => join_cols.extend(columns.iter().cloned()),
                JoinSource::VirtualTable { .. } => join_cols.extend(
                    [
                        "class_name",
                        "instance_count",
                        "shallow_total",
                        "retained_total",
                        "dense_idx",
                        "root_type",
                        "root_type_name",
                        "serial",
                        "obj_idx",
                        "name",
                        "is_daemon",
                        "priority",
                    ]
                    .map(String::from),
                ),
                JoinSource::Subquery { .. } => {}
            }
        }
        let subquery_from = !class_scan;
        let from_refs = q.from_refs.clone();
        let skip = |n: &str| {
            (aliases.contains(n) && !from_refs.iter().any(|f| f == n))
                || from_alias.as_deref() == Some(n)
                || join_cols.contains(n)
                || n.starts_with(HIDDEN_KEY_PREFIX)
                || n.starts_with(WRAP_COL_PREFIX)
                || (subquery_from && !plain_cols.iter().any(|c| c == n))
        };
        if class_scan {
            having_text_keys(q, &skip);
        }
        for it in q.select.iter_mut() {
            tp_item(it, &skip);
        }
        if let Some(w) = q.where_.as_mut() {
            tp_pred(w, &skip);
        }
        if let Some(h) = q.having.as_mut() {
            tp_pred(h, &skip);
        }
        if let Some(ob) = q.order_by.as_mut() {
            ob.keys.iter_mut().for_each(|(e, _)| tp_expr(e, &skip));
        }
        q.group_by.iter_mut().for_each(|e| tp_expr(e, &skip));
        if class_scan {
            promote_join_on_text(q, &skip);
        }
    }
    if class_scan {
        path_array_bases(q);
    }
    if !plain_cols.is_empty() {
        pull_down_into_subquery(q);
    }
    // Over a subquery / VALUES row source the text promotion of `col = "x"` is moot: the column
    // already holds the text (and a leftover `toString` path would be rejected as such).
    if matches!(q.from, FromSource::Subquery(_) | FromSource::Values { .. }) {
        let mut f = |a: &Attr| -> Option<Expr> {
            if let Attr::RefPath { hops, tail, .. } = a {
                if let (1, Attr::ToString(t)) = (hops.len(), tail.as_ref()) {
                    if *t == hops[0] {
                        return Some(Expr::Attr(Attr::Field(t.clone())));
                    }
                }
            }
            None
        };
        if let Some(w) = q.where_.as_mut() {
            wl_map_pred(w, &mut f);
        }
        if let Some(h) = q.having.as_mut() {
            wl_map_pred(h, &mut f);
        }
    }
    wrap_late_mixes(q);
    // Subqueries in predicates and JOIN sources are queries of their own.
    fn in_pred(p: &mut Predicate) {
        match p {
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                in_pred(a);
                in_pred(b);
            }
            Predicate::Not(a) => in_pred(a),
            Predicate::InSubquery { inner, .. } | Predicate::Exists { inner, .. } => {
                let prev = NO_WRAP.with(|f| f.replace(true));
                promote_text_receivers(inner);
                NO_WRAP.with(|f| f.set(prev));
            }
            _ => {}
        }
    }
    if let Some(w) = q.where_.as_mut() {
        in_pred(w);
    }
    if let Some(h) = q.having.as_mut() {
        in_pred(h);
    }
    for j in q.joins.iter_mut() {
        if let crate::query::ast::JoinSource::Subquery { query, .. } = &mut j.source {
            promote_text_receivers(query);
        }
    }
    if let FromSource::Subquery(inner) = &mut q.from {
        promote_text_receivers(inner);
    }
    for b in q
        .union_branches
        .iter_mut()
        .chain(q.intersect_branches.iter_mut())
        .chain(q.except_branches.iter_mut())
    {
        promote_text_receivers(b);
    }
}

/// `COUNT(*) FILTER (WHERE i.next.name = "world")` / `i.name LIKE "h%"`: a String field or a
/// path ending in one is compared as text. Returns whether anything was promoted (the query
/// then runs over an inner scan that materialises the text).
fn promote_filter_text(p: &mut Predicate, skip: &dyn Fn(&str) -> bool) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            let x = promote_filter_text(a, skip);
            let y = promote_filter_text(b, skip);
            x || y
        }
        Predicate::Not(a) => promote_filter_text(a, skip),
        Predicate::Compare { lhs, rhs, op } => {
            if !matches!(
                op,
                CompareOp::Eq
                    | CompareOp::Ne
                    | CompareOp::Like
                    | CompareOp::NotLike
                    | CompareOp::Lt
                    | CompareOp::Le
                    | CompareOp::Gt
                    | CompareOp::Ge
            ) {
                return false;
            }
            let l_lit = matches!(lhs, Expr::Lit(Value::Str(_)));
            let r_lit = matches!(rhs, Expr::Lit(Value::Str(_)));
            if l_lit == r_lit {
                return false;
            }
            let side = if r_lit { lhs } else { rhs };
            match side {
                Expr::Attr(Attr::Field(n)) if !skip(n) => {
                    let n = n.clone();
                    *side = Expr::Attr(Attr::RefPath {
                        hops: vec![n.clone()],
                        tail: Box::new(Attr::ToString(n)),
                        role: RefRole::ProjectionOnly,
                    });
                    true
                }
                Expr::Attr(Attr::RefPath { hops, tail, role })
                    if *role != RefRole::ForeignHead && !hops.first().is_some_and(|h| skip(h)) =>
                {
                    if let Attr::Field(t) = tail.as_ref() {
                        let t = t.clone();
                        hops.push(t.clone());
                        **tail = Attr::ToString(t);
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// `GROUP BY i.name HAVING i.name = "hello"` (or a text function / `LIKE` over a grouped String
/// field): the group key is compared as text. Every use of such a field in the query becomes
/// `COALESCE(text of the String, the field)`, so the groups, the select list and the HAVING
/// all see the same value (a number stays a number).
fn having_text_keys(q: &mut Query, skip: &dyn Fn(&str) -> bool) {
    if q.group_by.is_empty() || q.having.is_none() {
        return;
    }
    let mut fields: Vec<String> = Vec::new();
    let mut note = |e: &Expr, other_is_text: bool, fields: &mut Vec<String>| {
        if let Expr::Attr(Attr::Field(n)) = e {
            if other_is_text && !skip(n) && !fields.contains(n) {
                fields.push(n.clone());
            }
        }
    };
    fn walk(
        p: &Predicate,
        fields: &mut Vec<String>,
        note: &mut dyn FnMut(&Expr, bool, &mut Vec<String>),
    ) {
        match p {
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                walk(a, fields, note);
                walk(b, fields, note);
            }
            Predicate::Not(a) => walk(a, fields, note),
            Predicate::Compare { lhs, rhs, .. } => {
                let l_lit = matches!(lhs, Expr::Lit(Value::Str(_)));
                let r_lit = matches!(rhs, Expr::Lit(Value::Str(_)));
                note(lhs, r_lit, fields);
                note(rhs, l_lit, fields);
                for e in [lhs, rhs] {
                    if let Expr::Method { receiver, name, .. } = e {
                        if TEXT_FNS.iter().any(|m| m.eq_ignore_ascii_case(name)) {
                            note(receiver, true, fields);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(h) = &q.having {
        walk(h, &mut fields, &mut note);
    }
    if fields.is_empty() {
        return;
    }
    let mut f = |a: &Attr| -> Option<Expr> {
        let Attr::Field(n) = a else { return None };
        if !fields.contains(n) {
            return None;
        }
        Some(Expr::Coalesce(vec![
            Expr::Attr(Attr::RefPath {
                hops: vec![n.clone()],
                tail: Box::new(Attr::ToString(n.clone())),
                role: RefRole::ProjectionOnly,
            }),
            Expr::Attr(a.clone()),
        ]))
    };
    let mut out = q.clone();
    let mut ok = true;
    for it in out.select.iter_mut() {
        ok &= wl_map_item(it, &mut f);
    }
    for e in out.group_by.iter_mut() {
        ok &= wl_map_expr(e, &mut f);
    }
    if let Some(h) = out.having.as_mut() {
        ok &= wl_map_pred(h, &mut f);
    }
    if ok {
        *q = out;
        TEXT_WRAP.with(|c| c.set(true));
    }
}

/// `JOIN (VALUES ("hello","one")) v(k, tag) ON i.name = v.k`: the VALUES column holds text,
/// so the heap-side String field is compared as text (and text functions in `ON` read text).
fn promote_join_on_text(q: &mut Query, skip: &dyn Fn(&str) -> bool) {
    use crate::query::ast::{JoinSource, Value};
    let alias_of_from = q.alias.clone();
    for j in q.joins.iter_mut() {
        // Text functions in the `ON` (`ON UPPER(i.name) = v.k`) read the String's text. The
        // promoted paths are marked as resolved against the FROM alias (`PredicateCritical`)
        // because the join lift normalizes the `ON` again.
        for side in [&mut j.on.lhs, &mut j.on.rhs] {
            let mut n = side.clone();
            normalize_expr(&mut n, alias_of_from.as_deref());
            let before = n.clone();
            tp_expr(&mut n, skip);
            if n != before {
                let mut resolved = |a: &Attr| -> Option<Expr> {
                    if let Attr::RefPath { hops, tail, role } = a {
                        if *role == RefRole::ProjectionOnly {
                            return Some(Expr::Attr(Attr::RefPath {
                                hops: hops.clone(),
                                tail: tail.clone(),
                                role: RefRole::PredicateCritical,
                            }));
                        }
                    }
                    None
                };
                wl_map_expr(&mut n, &mut resolved);
                *side = n;
            }
        }
        let JoinSource::Values {
            rows,
            columns,
            alias,
        } = &j.source
        else {
            continue;
        };
        let text_col = |c: &str| -> bool {
            let Some(ci) = columns.iter().position(|x| x == c) else {
                return false;
            };
            let mut any = false;
            for r in rows {
                match r.get(ci) {
                    Some(Value::Str(_)) => any = true,
                    Some(Value::Null) | None => {}
                    _ => return false,
                }
            }
            any
        };
        let join_col = |e: &Expr| -> Option<String> {
            match e {
                Expr::Attr(Attr::Field(n)) => Some(
                    n.strip_prefix(&format!("{alias}."))
                        .unwrap_or(n.as_str())
                        .to_string(),
                ),
                Expr::Attr(Attr::RefPath { hops, tail, .. })
                    if hops.len() == 1 && hops[0] == *alias =>
                {
                    match tail.as_ref() {
                        Attr::Field(c) => Some(c.clone()),
                        _ => None,
                    }
                }
                _ => None,
            }
        };
        // The `ON` is still raw here (the join lift normalizes it later): look at normalized
        // copies, and replace the raw heap side only when it is promoted.
        let mut nl = j.on.lhs.clone();
        let mut nr = j.on.rhs.clone();
        normalize_expr(&mut nl, alias_of_from.as_deref());
        normalize_expr(&mut nr, alias_of_from.as_deref());
        let lhs_is_join = crate::query::run::expr_references_alias(&j.on.lhs, alias);
        let (heap_n, join_n, heap_raw) = if lhs_is_join {
            (nr, nl, &mut j.on.rhs)
        } else {
            (nl, nr, &mut j.on.lhs)
        };
        let Some(col) = join_col(&join_n) else {
            continue;
        };
        if !text_col(&col) {
            continue;
        }
        if let Expr::Attr(Attr::Field(f)) = &heap_n {
            if !skip(f) && alias_of_from.as_deref() != Some(f.as_str()) {
                // `PredicateCritical`: already resolved against the FROM alias (the join lift
                // normalizes `ON` again and must not take the head for a foreign alias).
                *heap_raw = Expr::Attr(Attr::RefPath {
                    hops: vec![f.clone()],
                    tail: Box::new(Attr::ToString(f.clone())),
                    role: RefRole::PredicateCritical,
                });
            }
        }
    }
}

/// `h.data[1]`: the array is reached through the reference field `data`. Spell the base as a
/// one-hop reference path so the reference walk records that field's edges.
fn path_array_bases(q: &mut Query) {
    let alias = q.alias.clone();
    let base_path = |b: &Attr| -> Option<Attr> {
        match b {
            Attr::Field(n)
                if alias.as_deref() != Some(n.as_str())
                    && !n.starts_with(HIDDEN_KEY_PREFIX)
                    && !n.starts_with(WRAP_COL_PREFIX) =>
            {
                Some(Attr::RefPath {
                    hops: vec![n.clone()],
                    tail: Box::new(Attr::ObjectId),
                    role: RefRole::ProjectionOnly,
                })
            }
            _ => None,
        }
    };
    let mut f = |a: &Attr| -> Option<Expr> {
        match a {
            Attr::ArrayIndex { base, index } => base_path(base).map(|b| {
                Expr::Attr(Attr::ArrayIndex {
                    base: Box::new(b),
                    index: index.clone(),
                })
            }),
            Attr::ArraySlice { base, start, end } => base_path(base).map(|b| {
                Expr::Attr(Attr::ArraySlice {
                    base: Box::new(b),
                    start: start.clone(),
                    end: end.clone(),
                })
            }),
            _ => None,
        }
    };
    for it in q.select.iter_mut() {
        wl_map_item(it, &mut f);
    }
    if let Some(w) = q.where_.as_mut() {
        wl_map_pred(w, &mut f);
    }
    if let Some(h) = q.having.as_mut() {
        wl_map_pred(h, &mut f);
    }
    if let Some(ob) = q.order_by.as_mut() {
        for (e, _) in ob.keys.iter_mut() {
            wl_map_expr(e, &mut f);
        }
    }
    for e in q.group_by.iter_mut() {
        wl_map_expr(e, &mut f);
    }
}

/// `SELECT x.nx.qty, UPPER(x.n) FROM (SELECT i.next AS nx, i.name AS n ...) x`: a path or text
/// function over a column that carries an instance field of the inner class is computed by the
/// inner scan (`i.next.qty`, `toString(i.name)`) as an extra hidden column, and the outer reads
/// that column.
fn pull_down_into_subquery(q: &mut Query) {
    use crate::query::ast::FromSource;
    let FromSource::Subquery(inner) = &q.from else {
        return;
    };
    let mut cols: Vec<(String, String)> = Vec::new(); // (column name, inner field)
    for (i, it) in inner.select.iter().enumerate() {
        if let SelectItem::Attr(Attr::Field(f)) = it {
            let name = inner
                .select_aliases
                .get(i)
                .and_then(|a| a.clone())
                .unwrap_or_else(|| f.clone());
            cols.push((name, f.clone()));
        }
    }
    let mut out = q.clone();
    let mut added: Vec<Attr> = Vec::new();
    let mut f = |a: &Attr| -> Option<Expr> {
        // `x.d[0]` / `x.d[1:3]` over a carried array column: the inner scan reads `h.data[0]`.
        let sub = match a {
            Attr::ArrayIndex { base, index } if matches!(index.as_ref(), Expr::Lit(_)) => {
                if let Attr::Field(n) = base.as_ref() {
                    let (_, field) = cols.iter().find(|(c, _)| c == n)?;
                    Some(Attr::ArrayIndex {
                        base: Box::new(Attr::Field(field.clone())),
                        index: index.clone(),
                    })
                } else {
                    None
                }
            }
            Attr::ArraySlice { base, start, end }
                if start.as_deref().is_none_or(|e| matches!(e, Expr::Lit(_)))
                    && end.as_deref().is_none_or(|e| matches!(e, Expr::Lit(_))) =>
            {
                if let Attr::Field(n) = base.as_ref() {
                    let (_, field) = cols.iter().find(|(c, _)| c == n)?;
                    Some(Attr::ArraySlice {
                        base: Box::new(Attr::Field(field.clone())),
                        start: start.clone(),
                        end: end.clone(),
                    })
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(na) = sub {
            let i = match added.iter().position(|x| *x == na) {
                Some(i) => i,
                None => {
                    added.push(na);
                    added.len() - 1
                }
            };
            return Some(Expr::Attr(Attr::Field(format!("__pd{i}"))));
        }
        let Attr::RefPath { hops, tail, .. } = a else {
            return None;
        };
        let (_, field) = cols.iter().find(|(n, _)| *n == hops[0])?;
        let mut h = vec![field.clone()];
        h.extend(hops[1..].iter().cloned());
        let tail = match tail.as_ref() {
            Attr::ToString(_) => Attr::ToString(h.last().cloned().unwrap_or_default()),
            other => other.clone(),
        };
        let na = Attr::RefPath {
            hops: h,
            tail: Box::new(tail),
            role: RefRole::ProjectionOnly,
        };
        let i = match added.iter().position(|x| *x == na) {
            Some(i) => i,
            None => {
                added.push(na);
                added.len() - 1
            }
        };
        Some(Expr::Attr(Attr::Field(format!("__pd{i}"))))
    };
    let mut ok = true;
    for it in out.select.iter_mut() {
        ok &= wl_map_item(it, &mut f);
    }
    if let Some(w) = out.where_.as_mut() {
        ok &= wl_map_pred(w, &mut f);
    }
    if let Some(h) = out.having.as_mut() {
        ok &= wl_map_pred(h, &mut f);
    }
    if let Some(ob) = out.order_by.as_mut() {
        for (e, _) in ob.keys.iter_mut() {
            ok &= wl_map_expr(e, &mut f);
        }
    }
    for e in out.group_by.iter_mut() {
        ok &= wl_map_expr(e, &mut f);
    }
    if !ok || added.is_empty() {
        return;
    }
    if let FromSource::Subquery(inner) = &mut out.from {
        if inner.select_aliases.len() < inner.select.len() {
            inner.select_aliases.resize(inner.select.len(), None);
        }
        for (i, a) in added.into_iter().enumerate() {
            inner.select.push(SelectItem::Attr(a));
            inner.select_aliases.push(Some(format!("__pd{i}")));
        }
    }
    *q = out;
}

fn attr_is_late_leaf(a: &Attr) -> bool {
    match a {
        Attr::RetainedHeapSize | Attr::DominatorDepth | Attr::DominatorClass => true,
        Attr::DominatorOf(_) => true,
        Attr::RefPath { tail, .. } => attr_is_late_leaf(tail),
        _ => false,
    }
}

/// Replace every attribute leaf of `e` by `f(attr)` (when it answers `Some`).
/// Returns `false` for a node the wrapping cannot rewrite.
fn wl_map_expr(e: &mut Expr, f: &mut dyn FnMut(&Attr) -> Option<Expr>) -> bool {
    match e {
        Expr::Attr(a) => {
            if let Some(n) = f(a) {
                *e = n;
            }
            true
        }
        Expr::Lit(_) => true,
        Expr::Binary { lhs, rhs, .. } | Expr::NullIf { lhs, rhs } => {
            wl_map_expr(lhs, f) && wl_map_expr(rhs, f)
        }
        Expr::Unary { arg, .. } => wl_map_expr(arg, f),
        Expr::Cast { expr, .. } => wl_map_expr(expr, f),
        Expr::Method { receiver, args, .. } => {
            wl_map_expr(receiver, f) && args.iter_mut().all(|a| wl_map_expr(a, f))
        }
        Expr::Coalesce(args) => args.iter_mut().all(|a| wl_map_expr(a, f)),
        Expr::Case { branches, else_ } => {
            branches
                .iter_mut()
                .all(|(p, x)| wl_map_pred(p, f) && wl_map_expr(x, f))
                && else_.as_mut().is_none_or(|x| wl_map_expr(x, f))
        }
        Expr::Aggregate { arg, .. } => matches!(**arg, SelectItem::Star) || wl_map_item(arg, f),
    }
}

fn wl_map_pred(p: &mut Predicate, f: &mut dyn FnMut(&Attr) -> Option<Expr>) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => wl_map_pred(a, f) && wl_map_pred(b, f),
        Predicate::Not(a) => wl_map_pred(a, f),
        Predicate::Bool(_) => true,
        Predicate::Compare { lhs, rhs, .. } => wl_map_expr(lhs, f) && wl_map_expr(rhs, f),
        Predicate::Exists { .. } => true,
        Predicate::InstanceOf(_) | Predicate::InSubquery { .. } => false,
    }
}

fn wl_map_item(it: &mut SelectItem, f: &mut dyn FnMut(&Attr) -> Option<Expr>) -> bool {
    match it {
        SelectItem::Attr(a) => {
            match f(a) {
                Some(Expr::Attr(n)) => *a = n,
                Some(other) => *it = SelectItem::Expr(Box::new(other)),
                None => {}
            }
            true
        }
        SelectItem::Expr(e) => wl_map_expr(e, f),
        SelectItem::Aggregate { arg, filter, .. } => {
            let arg_ok = matches!(**arg, SelectItem::Star) || wl_map_item(arg, f);
            arg_ok && filter.as_mut().is_none_or(|p| wl_map_pred(p, f))
        }
        SelectItem::Window { arg, over, .. } => {
            arg.as_mut().is_none_or(|a| wl_map_expr(a, f))
                && over.partition_by.iter_mut().all(|e| wl_map_expr(e, f))
                && over.order_by.iter_mut().all(|(e, _)| wl_map_expr(e, f))
        }
        SelectItem::ToString(a) => {
            // `toString(i)`: the text of the FROM object, an attribute like any other.
            match f(&Attr::ToString(a.clone())) {
                Some(Expr::Attr(n)) => *it = SelectItem::Attr(n),
                Some(other) => *it = SelectItem::Expr(Box::new(other)),
                None => {}
            }
            true
        }
        SelectItem::Star | SelectItem::Path { .. } | SelectItem::Jsonify { .. } => false,
    }
}

/// `(has a late leaf, has a plain field leaf)` of an expression.
fn wl_kinds_expr(e: &Expr, skip: &dyn Fn(&str) -> bool) -> (bool, bool) {
    let (mut late, mut field) = (false, false);
    let mut c = e.clone();
    wl_map_expr(&mut c, &mut |a| {
        if attr_is_late_leaf(a) {
            late = true;
        } else if matches!(a, Attr::Field(n) if !skip(n)) {
            field = true;
        }
        None
    });
    (late, field)
}

fn wl_kinds_pred(p: &Predicate, skip: &dyn Fn(&str) -> bool) -> (bool, bool) {
    let (mut late, mut field) = (false, false);
    let mut c = p.clone();
    wl_map_pred(&mut c, &mut |a| {
        if attr_is_late_leaf(a) {
            late = true;
        } else if matches!(a, Attr::Field(n) if !skip(n)) {
            field = true;
        }
        None
    });
    (late, field)
}

/// A predicate whose truth cannot be decided term by term: a plain field and a
/// late attribute under one comparison, `NOT` or `OR` (an `AND` of pure terms is
/// answered by the scan and the late window separately and stays as is).
fn wl_pred_mixes(p: &Predicate, skip: &dyn Fn(&str) -> bool) -> bool {
    match p {
        Predicate::And(a, b) => wl_pred_mixes(a, skip) || wl_pred_mixes(b, skip),
        Predicate::Or(..) | Predicate::Not(_) | Predicate::Compare { .. } => {
            let (l, f) = wl_kinds_pred(p, skip);
            l && f
        }
        _ => false,
    }
}

/// `@retainedHeapSize` (or another late attribute) combined with a plain field in one
/// term, and array subscripts under an aggregate, are not answerable in one pass: the scan
/// sees the field but not the late value, the late window the reverse. Materialise every
/// attribute of the query as a column of an inner `SELECT` over the class and run the
/// original query over those columns, which every engine answers correctly.
fn wrap_late_mixes(q: &mut Query) {
    use crate::query::ast::FromSource;
    let text_flag = TEXT_WRAP.with(|f| f.replace(false));
    if NO_WRAP.with(|f| f.get()) {
        return;
    }
    if !q.joins.is_empty()
        || q.retained_set
        || !q.union_branches.is_empty()
        || !q.intersect_branches.is_empty()
        || !q.except_branches.is_empty()
        || !matches!(q.from, FromSource::Class(_))
    {
        return;
    }
    if q.select_aliases.len() < q.select.len() {
        q.select_aliases.resize(q.select.len(), None);
    }
    let from_alias = q.alias.clone();
    let aliases: std::collections::HashSet<String> =
        q.select_aliases.iter().flatten().cloned().collect();
    let from_refs = q.from_refs.clone();
    let skip = |n: &str| {
        (aliases.contains(n) && !from_refs.iter().any(|f| f == n))
            || from_alias.as_deref() == Some(n)
    };
    // Trigger.
    let mut trigger = text_flag;
    let grouped = !q.group_by.is_empty()
        || q.select
            .iter()
            .any(|s| matches!(s, SelectItem::Aggregate { .. } | SelectItem::Window { .. }));
    let mut has_array_term = false;
    {
        let mut probe = q.clone();
        let mut see = |a: &Attr| -> Option<Expr> {
            if matches!(a, Attr::ArrayIndex { .. } | Attr::ArraySlice { .. }) {
                has_array_term = true;
            }
            None
        };
        for it in probe.select.iter_mut() {
            wl_map_item(it, &mut see);
        }
        if let Some(w) = probe.where_.as_mut() {
            wl_map_pred(w, &mut see);
        }
        if let Some(h) = probe.having.as_mut() {
            wl_map_pred(h, &mut see);
        }
        for e in probe.group_by.iter_mut() {
            wl_map_expr(e, &mut see);
        }
    }
    if grouped && has_array_term {
        trigger = true;
    }
    // `COUNT(i.next.name)` / `COALESCE(i.next.name, "x")`: a path ending in a reference
    // field is only readable as a projected column (the scan's tail capture holds
    // scalars), so its value is materialised in the inner scan.
    let ref_tail = |it: &SelectItem| -> bool {
        let mut hit = false;
        // The aggregate's argument only: a FILTER predicate keeps its own late walk.
        let mut c = match it {
            SelectItem::Aggregate { arg, .. } => (**arg).clone(),
            other => other.clone(),
        };
        wl_map_item(&mut c, &mut |a| {
            if matches!(a, Attr::RefPath { tail, .. } if matches!(tail.as_ref(), Attr::Field(_))) {
                hit = true;
            }
            None
        });
        hit
    };
    for it in &q.select {
        let applies = match it {
            SelectItem::Aggregate { func, .. } => matches!(
                func,
                crate::query::ast::AggFunc::Count | crate::query::ast::AggFunc::CountDistinct
            ),
            SelectItem::Expr(e) => matches!(e.as_ref(), Expr::Coalesce(_) | Expr::NullIf { .. }),
            _ => false,
        };
        if applies && ref_tail(it) {
            trigger = true;
        }
    }
    let mixed = |e: &Expr| {
        let (l, f) = wl_kinds_expr(e, &skip);
        l && f
    };
    // A late attribute inside an expression (`@dominatorDepth + 1`, `CASE WHEN
    // @dominatorDepth > 1 ..`) or an aggregate FILTER is read as a column of the inner scan too:
    // the scan-time expression evaluator has no value for it.
    let has_late = |e: &Expr| {
        let mut dom = false;
        let mut c = e.clone();
        wl_map_expr(&mut c, &mut |a| {
            let tail = match a {
                Attr::RefPath { tail, .. } => tail.as_ref(),
                other => other,
            };
            if matches!(
                tail,
                Attr::DominatorDepth | Attr::DominatorClass | Attr::DominatorOf(_)
            ) {
                dom = true;
            }
            None
        });
        dom
    };
    for it in &q.select {
        let hit = match it {
            SelectItem::Expr(e) => mixed(e) || has_late(e),
            SelectItem::Aggregate { arg, filter, .. } => {
                let a = match &**arg {
                    SelectItem::Expr(e) => mixed(e) || has_late(e),
                    _ => false,
                };
                let f = filter.as_ref().is_some_and(|p| wl_kinds_pred(p, &skip).0);
                a || f
            }
            SelectItem::Window { arg, over, .. } => {
                arg.as_ref().is_some_and(|e| mixed(e))
                    || over.partition_by.iter().any(&mixed)
                    || over.order_by.iter().any(|(e, _)| mixed(e))
            }
            _ => false,
        };
        trigger |= hit;
    }
    if let Some(w) = &q.where_ {
        trigger |= wl_pred_mixes(w, &skip);
    }
    if let Some(h) = &q.having {
        trigger |= wl_pred_mixes(h, &skip);
    }
    if let Some(ob) = &q.order_by {
        trigger |= ob.keys.iter().any(|(e, _)| mixed(e));
    }
    trigger |= q.group_by.iter().any(&mixed);
    if !trigger {
        return;
    }
    // Rewrite a copy; commit only when every node was rewritable.
    let names: Vec<String> = crate::query::execute::query_columns(q)
        .into_iter()
        .map(|c| c.name)
        .collect();
    let mut out = q.clone();
    // `SELECT i` / `SELECT *` (the object itself) is the FROM alias as a column.
    if let Some(al) = from_alias.as_deref() {
        for (i, it) in out.select.iter_mut().enumerate() {
            if matches!(it, SelectItem::Star) {
                *it = SelectItem::Attr(Attr::Field(al.to_string()));
                if out.select_aliases[i].is_none() {
                    out.select_aliases[i] = Some(al.to_string());
                }
            }
        }
    }
    let mut cols: Vec<Attr> = Vec::new();
    let mut bad = false;
    let mut hoist = |a: &Attr| -> Option<Expr> {
        match a {
            // The FROM alias itself (the object) is a column of the inner scan like any
            // attribute; a SELECT alias name stays a reference to that output column.
            Attr::Field(n) if skip(n) && from_alias.as_deref() != Some(n.as_str()) => {
                return None;
            }
            Attr::RefPath {
                role: crate::query::ast::RefRole::ForeignHead,
                ..
            } => {
                bad = true;
                return None;
            }
            _ => {}
        }
        let i = match cols.iter().position(|c| c == a) {
            Some(i) => i,
            None => {
                cols.push(a.clone());
                cols.len() - 1
            }
        };
        Some(Expr::Attr(Attr::Field(format!("{WRAP_COL_PREFIX}{i}"))))
    };
    let mut ok = true;
    for it in out.select.iter_mut() {
        ok &= wl_map_item(it, &mut hoist);
    }
    if let Some(w) = out.where_.as_mut() {
        ok &= wl_map_pred(w, &mut hoist);
    }
    if let Some(h) = out.having.as_mut() {
        ok &= wl_map_pred(h, &mut hoist);
    }
    if let Some(ob) = out.order_by.as_mut() {
        for (e, _) in ob.keys.iter_mut() {
            ok &= wl_map_expr(e, &mut hoist);
        }
    }
    for e in out.group_by.iter_mut() {
        ok &= wl_map_expr(e, &mut hoist);
    }
    if !ok || bad || cols.is_empty() {
        return;
    }
    out.select_aliases = out
        .select_aliases
        .iter()
        .zip(names)
        .map(|(a, n)| Some(a.clone().unwrap_or(n)))
        .collect();
    let inner = Query {
        ctes: vec![],
        distinct: false,
        select: cols.iter().cloned().map(SelectItem::Attr).collect(),
        select_aliases: (0..cols.len())
            .map(|i| Some(format!("{WRAP_COL_PREFIX}{i}")))
            .collect(),
        retained_set: false,
        from: q.from.clone(),
        alias: q.alias.clone(),
        joins: Vec::new(),
        where_: None,
        order_by: None,
        limit: None,
        offset: None,
        union_branches: Vec::new(),
        union_all: false,
        union_limit: None,
        union_order_by: None,
        from_refs: Vec::new(),
        group_by: Vec::new(),
        having: None,
        intersect_branches: Vec::new(),
        except_branches: Vec::new(),
    };
    out.from = FromSource::Subquery(Box::new(inner));
    out.alias = None;
    *q = out;
}

/// A virtual table (`__classes__`, `__gc_roots__`, `__threads__`) has plain columns, not
/// String references: undo the `col = "text"` promotion to a `toString` path.
fn unpromote_vtable_strings(q: &mut Query) {
    if q.from.as_virtual_table().is_none() {
        return;
    }
    let mut f = |a: &Attr| -> Option<Expr> {
        if let Attr::RefPath { hops, tail, .. } = a {
            if let (true, Attr::ToString(t)) = (hops.len() == 1, tail.as_ref()) {
                if *t == hops[0] {
                    return Some(Expr::Attr(Attr::Field(t.clone())));
                }
            }
        }
        None
    };
    if let Some(w) = q.where_.as_mut() {
        wl_map_pred(w, &mut f);
    }
    if let Some(h) = q.having.as_mut() {
        wl_map_pred(h, &mut f);
    }
}

/// `SELECT i.qty FROM OBJECTS 18` (no alias): when every dotted name in the query starts with the
/// same head, that head is the alias of the single object (without it `i.qty` would be a reference
/// path through a field `i`, and read NULL).
fn infer_object_alias(q: &mut Query) {
    if q.alias.is_some() || !matches!(q.from, crate::query::ast::FromSource::Object { .. }) {
        return;
    }
    let mut heads: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut note = |a: &Attr| -> Option<Expr> {
        if let Attr::Field(n) = a {
            if let Some((h, _)) = n.split_once('.') {
                heads.insert(h.to_string());
            }
        }
        None
    };
    let mut probe = q.clone();
    for it in probe.select.iter_mut() {
        wl_map_item(it, &mut note);
    }
    if let Some(w) = probe.where_.as_mut() {
        wl_map_pred(w, &mut note);
    }
    if let Some(ob) = probe.order_by.as_mut() {
        for (e, _) in ob.keys.iter_mut() {
            wl_map_expr(e, &mut note);
        }
    }
    if heads.len() == 1 {
        q.alias = heads.into_iter().next();
    }
}

/// Schema-directed text semantics: with the FROM class's reference-typed fields known (from the
/// dump's class definitions), a plain reference field used as a sort key, a grouping key or the
/// argument of MIN / MAX is read as the text of the object it points to (a
/// String compares by its characters; any other object by its `<class> @ 0x<addr>` display,
/// which is its identity). Returns whether the query changed (it must then be planned again).
pub(crate) fn refine_with_ref_fields(q: &mut Query, is_ref: &dyn Fn(&str) -> bool) -> bool {
    use crate::query::ast::FromSource;
    if !matches!(q.from, FromSource::Class(_)) || !q.joins.is_empty() {
        return false;
    }
    let from_alias = q.alias.clone();
    if q.select_aliases.len() < q.select.len() {
        q.select_aliases.resize(q.select.len(), None);
    }
    let aliases: std::collections::HashSet<String> =
        q.select_aliases.iter().flatten().cloned().collect();
    let from_refs = q.from_refs.clone();
    let target = |n: &str| -> bool {
        is_ref(n)
            && from_alias.as_deref() != Some(n)
            && !n.starts_with(HIDDEN_KEY_PREFIX)
            && !n.starts_with(WRAP_COL_PREFIX)
            && !(aliases.contains(n) && !from_refs.iter().any(|f| f == n))
    };
    let text = |n: &str| Attr::RefPath {
        hops: vec![n.to_string()],
        tail: Box::new(Attr::ToString(n.to_string())),
        role: RefRole::ProjectionOnly,
    };
    let mut changed = false;
    // ORDER BY keys.
    if let Some(ob) = q.order_by.as_mut() {
        for (k, _) in ob.keys.iter_mut() {
            if let Expr::Attr(Attr::Field(n)) = k {
                if target(n) {
                    *k = Expr::Attr(text(n));
                    changed = true;
                }
            }
        }
    }
    // GROUP BY keys, and the same field in the select list / HAVING.
    let mut grouped: Vec<String> = Vec::new();
    for g in q.group_by.iter_mut() {
        if let Expr::Attr(Attr::Field(n)) = g {
            if target(n) {
                grouped.push(n.clone());
                *g = Expr::Attr(text(n));
                changed = true;
            }
        }
    }
    if !grouped.is_empty() {
        for (i, it) in q.select.iter_mut().enumerate() {
            if let SelectItem::Attr(Attr::Field(n)) = it {
                if grouped.contains(n) {
                    if q.select_aliases[i].is_none() {
                        q.select_aliases[i] = Some(n.clone());
                    }
                    *it = SelectItem::Attr(text(n));
                }
            }
        }
        let mut f = |a: &Attr| -> Option<Expr> {
            match a {
                Attr::Field(n) if grouped.contains(n) => Some(Expr::Attr(text(n))),
                _ => None,
            }
        };
        if let Some(h) = q.having.as_mut() {
            wl_map_pred(h, &mut f);
        }
    }
    // MIN / MAX over a reference field (COUNT(DISTINCT) keeps object identity).
    for it in q.select.iter_mut() {
        if let SelectItem::Aggregate { func, arg, .. } = it {
            if matches!(
                func,
                crate::query::ast::AggFunc::Min | crate::query::ast::AggFunc::Max
            ) {
                if let SelectItem::Attr(Attr::Field(n)) = arg.as_ref() {
                    if target(n) {
                        **arg = SelectItem::Attr(text(n));
                        changed = true;
                    }
                }
            }
        }
    }
    changed
}

/// `JOIN __classes__ c ON classof(i) = c.class_name`: the join is applied to the
/// scan's rows, which only carry the SELECT list, so a heap-side key that is not a
/// plain field (`classof(i)`, `@objectId`, ...) must be projected. It becomes a
/// hidden trailing select item (`__hkN`, removed from the visible result) and the
/// ON clause names that column.
fn hoist_vtable_join_keys(q: &mut Query) {
    use crate::query::ast::JoinSource;
    if !matches!(q.from, crate::query::ast::FromSource::Class(_))
        || q.select.iter().any(|s| {
            matches!(
                s,
                SelectItem::Aggregate { .. }
                    | SelectItem::Star
                    | SelectItem::Path { .. }
                    | SelectItem::Jsonify { .. }
            )
        })
    {
        return;
    }
    if q.select_aliases.len() < q.select.len() {
        q.select_aliases.resize(q.select.len(), None);
    }
    for ji in 0..q.joins.len() {
        let JoinSource::VirtualTable { alias, .. } = &q.joins[ji].source else {
            continue;
        };
        let alias = alias.clone();
        let on = &mut q.joins[ji].on;
        let side = if crate::query::run::expr_references_alias(&on.lhs, &alias) {
            &mut on.rhs
        } else {
            &mut on.lhs
        };
        let Expr::Attr(a) = side else { continue };
        if matches!(a, Attr::Field(_)) {
            continue;
        }
        let hidden = q
            .select_aliases
            .iter()
            .flatten()
            .filter(|n| is_hidden_key(n))
            .count();
        let name = format!("{HIDDEN_KEY_PREFIX}{hidden}");
        q.select.push(SelectItem::Attr(a.clone()));
        q.select_aliases.push(Some(name.clone()));
        *side = Expr::Attr(Attr::Field(name));
    }
}

/// Rewrite dotted `Attr::Field` values in a query into N-hop `Attr::RefPath`s,
/// now that the FROM alias is known. A field whose text contains a `.` is a
/// reference path: strip a leading `<alias>.` (the alias denotes the FROM
/// object itself), then split the remainder on `.`. If ≥ 2 segments remain, the
/// last is the scalar/attr tail and the earlier ones are reference hops. A
/// single remaining segment stays a plain `Field`. Role defaults to
/// `ProjectionOnly`; the planner fixes it to `PredicateCritical` for WHERE uses.
/// Only touches the query's own clauses — subqueries are normalized when they
/// are themselves parsed.
fn normalize_query_ref_paths(q: &mut Query) {
    // For VALUES sources the table alias lives inside FromSource::Values, not in
    // q.alias (which is the heap-scan alias set by `FROM <class> <alias>`). Fall
    // back to the Values alias so `WHERE t.col > x` normalises correctly.
    let alias: Option<String> = q.alias.clone().or_else(|| match &q.from {
        crate::query::ast::FromSource::Values { alias, .. }
        | crate::query::ast::FromSource::VirtualTable { alias, .. } => Some(alias.clone()),
        _ => None,
    });
    for item in &mut q.select {
        normalize_select_item(item, alias.as_deref());
    }
    if let Some(pred) = &mut q.where_ {
        normalize_predicate(pred, alias.as_deref());
    }
    if let Some(ob) = &mut q.order_by {
        for (key, _dir) in &mut ob.keys {
            normalize_expr(key, alias.as_deref());
        }
    }
    for e in &mut q.group_by {
        normalize_expr(e, alias.as_deref());
    }
    if let Some(pred) = &mut q.having {
        normalize_predicate_impl(pred, alias.as_deref(), false);
    }
}

/// `ORDER BY -q` / `ORDER BY s * -1` / `ORDER BY q + 0 DESC` where `q`, `s` are SELECT aliases:
/// the key is an expression over output columns, which no sort stage can look up by name. The
/// expression (with the aliases replaced by what they stand for, aggregates included) becomes a
/// hidden trailing select item, and the key names that column.
fn expr_contains_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Aggregate { .. } => true,
        Expr::Binary { lhs, rhs, .. } | Expr::NullIf { lhs, rhs } => {
            expr_contains_aggregate(lhs) || expr_contains_aggregate(rhs)
        }
        Expr::Unary { arg, .. } => expr_contains_aggregate(arg),
        Expr::Cast { expr, .. } => expr_contains_aggregate(expr),
        Expr::Coalesce(a) => a.iter().any(expr_contains_aggregate),
        Expr::Method { receiver, args, .. } => {
            expr_contains_aggregate(receiver) || args.iter().any(expr_contains_aggregate)
        }
        _ => false,
    }
}

fn hoist_alias_order_keys(q: &mut Query) -> Result<(), String> {
    if q.order_by.is_none()
        || !q.union_branches.is_empty()
        || !q.intersect_branches.is_empty()
        || !q.except_branches.is_empty()
        || q.retained_set
    {
        return Ok(());
    }
    if q.select_aliases.len() < q.select.len() {
        q.select_aliases.resize(q.select.len(), None);
    }
    let mut alias_exprs: std::collections::HashMap<String, Expr> = std::collections::HashMap::new();
    for (it, al) in q.select.iter().zip(q.select_aliases.iter()) {
        let Some(al) = al else { continue };
        if is_hidden_key(al) {
            continue;
        }
        let e = match it {
            SelectItem::Attr(a) => Some(Expr::Attr(a.clone())),
            SelectItem::Expr(e) => Some((**e).clone()),
            SelectItem::Aggregate {
                func,
                arg,
                filter: None,
            } => Some(Expr::Aggregate {
                func: *func,
                arg: arg.clone(),
            }),
            _ => None,
        };
        if let Some(e) = e {
            alias_exprs.insert(al.clone(), e);
        }
    }
    if alias_exprs.is_empty() {
        return Ok(());
    }
    let mut hidden: Vec<Expr> = Vec::new();
    let base = q
        .select_aliases
        .iter()
        .flatten()
        .filter(|a| is_hidden_key(a))
        .count();
    let Some(ob) = q.order_by.as_mut() else {
        return Ok(());
    };
    for (key, _) in ob.keys.iter_mut() {
        // A bare alias is an output column already.
        if matches!(key, Expr::Attr(Attr::Field(n)) if alias_exprs.contains_key(n)) {
            continue;
        }
        let mut uses_alias = false;
        let mut probe = key.clone();
        wl_map_expr(&mut probe, &mut |a| {
            if matches!(a, Attr::Field(n) if alias_exprs.contains_key(n)) {
                uses_alias = true;
            }
            None
        });
        if !uses_alias {
            continue;
        }
        let mut e = key.clone();
        rewrite_alias_refs_in_expr(&mut e, &alias_exprs);
        if expr_contains_aggregate(&e) {
            return Err(
                "ORDER BY an expression over an aggregate alias (`ORDER BY n * -1`) is not \
                 supported: order by the alias itself (`ORDER BY n DESC`) or add the \
                 expression to the select list and order by its alias"
                    .to_string(),
            );
        }
        let idx = match hidden.iter().position(|h| *h == e) {
            Some(i) => i,
            None => {
                hidden.push(e);
                hidden.len() - 1
            }
        };
        *key = Expr::Attr(Attr::Field(format!("{HIDDEN_KEY_PREFIX}{}", base + idx)));
    }
    for (i, e) in hidden.into_iter().enumerate() {
        q.select.push(match e {
            Expr::Attr(a) => SelectItem::Attr(a),
            other => SelectItem::Expr(Box::new(other)),
        });
        q.select_aliases
            .push(Some(format!("{HIDDEN_KEY_PREFIX}{}", base + i)));
    }
    Ok(())
}

/// Rewrite same-SELECT alias references inside later expression columns.
///
/// Example:
/// `SELECT @retainedHeapSize AS ret, ret - @usedHeapSize AS overhead ...`
/// becomes
/// `SELECT @retainedHeapSize AS ret, @retainedHeapSize - @usedHeapSize AS overhead ...`
///
/// Resolution is left-to-right: only aliases defined by earlier SELECT items are
/// visible. This keeps behavior deterministic and avoids forward-reference cycles.
fn rewrite_same_select_alias_exprs(q: &mut Query) {
    let mut alias_exprs: std::collections::HashMap<String, Expr> = std::collections::HashMap::new();
    let has_joins = !q.joins.is_empty();
    for (i, item) in q.select.iter_mut().enumerate() {
        // A window key that names a SELECT alias (`RANK() OVER (ORDER BY q)`) keeps the name:
        // the window is evaluated over the output columns, where `q` is a column, while the
        // expression behind it is not. (With a JOIN the join lift resolves it instead.)
        let keep_window_keys = !has_joins && matches!(item, SelectItem::Window { .. });
        if !keep_window_keys {
            rewrite_alias_refs_in_select_item(item, &alias_exprs);
        }
        if let Some(alias) = q.select_aliases.get(i).and_then(|a| a.as_ref()) {
            if let Some(e) = select_item_as_alias_expr(item) {
                alias_exprs.insert(alias.clone(), e);
            }
        }
    }
    // BUG: `SELECT s.coder AS c, COUNT(*) ... GROUP BY c` used to leave `c` as a
    // plain field lookup (always null), silently collapsing every row into one
    // group. A GROUP BY name that is a SELECT alias now means that column's
    // expression (SQL/MySQL/MAT behaviour: the alias takes precedence over a
    // same-named field). Aliases of aggregates stay unresolved here and are
    // rejected by the planner.
    for e in &mut q.group_by {
        rewrite_alias_refs_in_expr(e, &alias_exprs);
    }
}

fn select_item_as_alias_expr(item: &SelectItem) -> Option<Expr> {
    match item {
        SelectItem::Attr(a) => Some(Expr::Attr(a.clone())),
        SelectItem::Expr(e) => Some((**e).clone()),
        SelectItem::ToString(alias) => Some(Expr::Attr(Attr::ToString(alias.clone()))),
        _ => None,
    }
}

fn rewrite_alias_refs_in_select_item(
    item: &mut SelectItem,
    alias_exprs: &std::collections::HashMap<String, Expr>,
) {
    match item {
        SelectItem::Expr(e) => rewrite_alias_refs_in_expr(e, alias_exprs),
        SelectItem::Aggregate { arg, filter, .. } => {
            rewrite_alias_refs_in_select_item(arg, alias_exprs);
            if let Some(pred) = filter {
                rewrite_alias_refs_in_predicate(pred, alias_exprs);
            }
        }
        SelectItem::Window { arg, over, .. } => {
            if let Some(e) = arg {
                rewrite_alias_refs_in_expr(e, alias_exprs);
            }
            for e in &mut over.partition_by {
                rewrite_alias_refs_in_expr(e, alias_exprs);
            }
            for (e, _) in &mut over.order_by {
                rewrite_alias_refs_in_expr(e, alias_exprs);
            }
        }
        _ => {}
    }
}

fn rewrite_alias_refs_in_predicate(
    pred: &mut Predicate,
    alias_exprs: &std::collections::HashMap<String, Expr>,
) {
    match pred {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            rewrite_alias_refs_in_predicate(a, alias_exprs);
            rewrite_alias_refs_in_predicate(b, alias_exprs);
        }
        Predicate::Not(a) => rewrite_alias_refs_in_predicate(a, alias_exprs),
        Predicate::Compare { lhs, rhs, .. } => {
            rewrite_alias_refs_in_expr(lhs, alias_exprs);
            rewrite_alias_refs_in_expr(rhs, alias_exprs);
        }
        Predicate::InSubquery { lhs, .. } => rewrite_alias_refs_in_attr(lhs, alias_exprs),
        Predicate::Exists { .. } | Predicate::InstanceOf(_) | Predicate::Bool(_) => {}
    }
}

fn rewrite_alias_refs_in_expr(
    expr: &mut Expr,
    alias_exprs: &std::collections::HashMap<String, Expr>,
) {
    match expr {
        Expr::Attr(Attr::Field(name)) => {
            if let Some(repl) = alias_exprs.get(name) {
                *expr = repl.clone();
            }
        }
        Expr::Attr(a) => rewrite_alias_refs_in_attr(a, alias_exprs),
        Expr::Lit(_) => {}
        Expr::Binary { lhs, rhs, .. } => {
            rewrite_alias_refs_in_expr(lhs, alias_exprs);
            rewrite_alias_refs_in_expr(rhs, alias_exprs);
        }
        Expr::Unary { arg, .. } => rewrite_alias_refs_in_expr(arg, alias_exprs),
        Expr::Method { receiver, args, .. } => {
            rewrite_alias_refs_in_expr(receiver, alias_exprs);
            for a in args {
                rewrite_alias_refs_in_expr(a, alias_exprs);
            }
        }
        Expr::Aggregate { arg, .. } => rewrite_alias_refs_in_select_item(arg, alias_exprs),
        Expr::Case { branches, else_ } => {
            for (pred, then_e) in branches {
                rewrite_alias_refs_in_predicate(pred, alias_exprs);
                rewrite_alias_refs_in_expr(then_e, alias_exprs);
            }
            if let Some(e) = else_ {
                rewrite_alias_refs_in_expr(e, alias_exprs);
            }
        }
        Expr::Coalesce(args) => {
            for a in args {
                rewrite_alias_refs_in_expr(a, alias_exprs);
            }
        }
        Expr::NullIf { lhs, rhs } => {
            rewrite_alias_refs_in_expr(lhs, alias_exprs);
            rewrite_alias_refs_in_expr(rhs, alias_exprs);
        }
        Expr::Cast { expr, .. } => rewrite_alias_refs_in_expr(expr, alias_exprs),
    }
}

fn rewrite_alias_refs_in_attr(
    attr: &mut Attr,
    alias_exprs: &std::collections::HashMap<String, Expr>,
) {
    match attr {
        Attr::ToHex(inner) => rewrite_alias_refs_in_expr(inner, alias_exprs),
        Attr::RefPath { tail, .. } => rewrite_alias_refs_in_attr(tail, alias_exprs),
        Attr::ArrayIndex { base, index } => {
            rewrite_alias_refs_in_attr(base, alias_exprs);
            rewrite_alias_refs_in_expr(index, alias_exprs);
        }
        Attr::ArraySlice { base, start, end } => {
            rewrite_alias_refs_in_attr(base, alias_exprs);
            if let Some(s) = start {
                rewrite_alias_refs_in_expr(s, alias_exprs);
            }
            if let Some(e) = end {
                rewrite_alias_refs_in_expr(e, alias_exprs);
            }
        }
        Attr::Field(name) => {
            if let Some(Expr::Attr(a)) = alias_exprs.get(name) {
                *attr = a.clone();
            }
        }
        _ => {}
    }
}

/// `toString(h.route)` / `toString(h.ctx.route)`: the argument is a field path
/// below the FROM alias, not the alias itself. Lower it to a `RefPath` whose
/// tail decodes the String the last hop points to (non-String targets keep the
/// object rendering; null/missing arrays yield null). Returns `None` for the
/// bare alias (`toString(h)`) or an argument without a dotted path.
fn tostring_path(arg: &str, alias: Option<&str>) -> Option<Attr> {
    let stripped = match alias {
        Some(al) => arg.strip_prefix(&format!("{al}.")).unwrap_or(arg),
        None => arg,
    };
    // `toString(name)`: an unqualified identifier that is not the FROM alias names
    // a field of the FROM object (like `SELECT name FROM ..`), not the object.
    let bare_field = !arg.contains('.') && alias.is_some_and(|al| al != arg);
    if (!arg.contains('.') && !bare_field) || stripped.is_empty() {
        return None;
    }
    let hops: Vec<String> = stripped.split('.').map(str::to_string).collect();
    let last = hops.last().cloned().unwrap_or_default();
    let foreign = !bare_field && alias.is_some_and(|al| !arg.starts_with(&format!("{al}.")));
    Some(Attr::RefPath {
        hops,
        tail: Box::new(Attr::ToString(last)),
        role: if foreign {
            crate::query::ast::RefRole::ForeignHead
        } else {
            crate::query::ast::RefRole::ProjectionOnly
        },
    })
}

fn normalize_select_item(item: &mut SelectItem, alias: Option<&str>) {
    // If this item is exactly the bare alias name (no dot), rewrite it to Star —
    // the alias denotes the FROM object itself, just like `*`. This must fire
    // BEFORE the Attr branch's normalize_attr call so dotted paths (`s.field`)
    // are handled by normalize_attr while bare `s` becomes Star.
    if let SelectItem::Attr(Attr::Field(name)) = &*item {
        if let Some(al) = alias {
            if name == al && !name.contains('.') {
                *item = SelectItem::Star;
                return;
            }
        }
    }
    match item {
        SelectItem::Attr(a) => normalize_attr(a, alias),
        SelectItem::Aggregate { arg, filter, .. } => {
            normalize_select_item(arg, alias);
            // `FILTER (WHERE i.next.qty > 0)`: strip the alias and lower paths like
            // a WHERE does. No text promotion (`i.name = "x"` stays a field compare
            // so the planner can still refuse a FILTER over decoded text).
            if let Some(p) = filter {
                normalize_predicate_impl(p, alias, false);
            }
        }
        SelectItem::Star => {}
        // `path(a, b)` operands are already resolved to Alias/Class at parse time;
        // they carry no dotted RefPath to normalize.
        SelectItem::Path { .. } => {}
        // `toString(s)` carries the alias; `toString(s.f.g)` is a field path.
        SelectItem::ToString(arg) => {
            if let Some(path) = tostring_path(arg, alias) {
                *item = SelectItem::Attr(path);
            }
        }
        // `jsonify(s)` likewise carries only the FROM alias (plus an optional
        // literal depth), so there is no dotted path to normalize.
        SelectItem::Jsonify { .. } => {}
        SelectItem::Expr(e) => {
            normalize_expr(e, alias);
            // Lowering `e.getKey()`/`e.getValue()` in `normalize_expr` turns the
            // Method node into `Expr::Attr(RefPath)`. Fold that lone-attr Expr back
            // to `SelectItem::Attr` so it flows through the SAME planner/refwalk
            // path as `s.value.@length` (which the parser folds identically at
            // parse time via the `expr_item` combinator). Without this fold the
            // RefPath would sit inside a `SelectItem::Expr` that the refwalk hop
            // collector does not descend into.
            if let Expr::Attr(a) = e.as_ref() {
                *item = SelectItem::Attr(a.clone());
            }
        }
        // Window functions carry their own expressions; no alias-normalization needed
        // for the OVER clause (partition/order exprs already use column names, not aliases).
        SelectItem::Window { .. } => {}
    }
}

fn normalize_predicate(pred: &mut Predicate, alias: Option<&str>) {
    normalize_predicate_impl(pred, alias, true);
}

/// `promote_strings`: promote `field op "text"` to a decoded-String path. Not for
/// HAVING, whose operands name output columns / group keys (`HAVING c = "x"` with
/// `SELECT toString(..) AS c`), never heap fields.
fn normalize_predicate_impl(pred: &mut Predicate, alias: Option<&str>, promote_strings: bool) {
    match pred {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            normalize_predicate_impl(a, alias, promote_strings);
            normalize_predicate_impl(b, alias, promote_strings);
        }
        Predicate::Not(a) => normalize_predicate_impl(a, alias, promote_strings),
        Predicate::Compare { lhs, rhs, op } => {
            normalize_expr(lhs, alias);
            normalize_expr(rhs, alias);
            // Promote `Field("f") op "string"` to `RefPath{hops:["f"], tail:ToString}`.
            // A bare Field on an Object-typed (String-ref) field returns Null at
            // scan time; promoting it to a RefPath routes through the RefWalk late
            // phase where the String can be decoded. LIKE/NOT LIKE also get this.
            let is_str_op = promote_strings
                && matches!(
                    op,
                    CompareOp::Eq
                        | CompareOp::Ne
                        | CompareOp::Like
                        | CompareOp::NotLike
                        | CompareOp::Lt
                        | CompareOp::Le
                        | CompareOp::Gt
                        | CompareOp::Ge
                );
            if is_str_op {
                // `i.next.name = "x"`: the path ends in a String-valued field, so
                // compare the text of the String it points to.
                let l_lit = expr_is_textual(lhs);
                let r_lit = expr_is_textual(rhs);
                let side = if r_lit && !l_lit {
                    Some(&mut *lhs)
                } else if l_lit && !r_lit {
                    Some(&mut *rhs)
                } else {
                    None
                };
                if let Some(Expr::Attr(Attr::RefPath { hops, tail, role })) = side {
                    if *role == crate::query::ast::RefRole::ForeignHead {
                        // `v.tag` of a JOIN source / outer alias is not a heap path.
                    } else if let Attr::Field(t) = tail.as_ref() {
                        let t = t.clone();
                        hops.push(t.clone());
                        **tail = Attr::ToString(t);
                    }
                }
                // `COALESCE(i.name, "none") = "world"`: the String fields among the arguments
                // are compared as text.
                let text_cmp = expr_is_textual(lhs) || expr_is_textual(rhs);
                for e in [&mut *lhs, &mut *rhs] {
                    if !text_cmp {
                        break;
                    }
                    if let Expr::Coalesce(args) = e {
                        for a in args.iter_mut() {
                            match a {
                                Expr::Attr(Attr::Field(n)) if !n.is_empty() => {
                                    let n = n.clone();
                                    *a = Expr::Attr(Attr::RefPath {
                                        hops: vec![n.clone()],
                                        tail: Box::new(Attr::ToString(n)),
                                        role: crate::query::ast::RefRole::ProjectionOnly,
                                    });
                                }
                                Expr::Attr(Attr::RefPath { hops, tail, role })
                                    if *role != crate::query::ast::RefRole::ForeignHead =>
                                {
                                    if let Attr::Field(t) = tail.as_ref() {
                                        let t = t.clone();
                                        hops.push(t.clone());
                                        **tail = Attr::ToString(t);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                let rhs_is_str = expr_is_textual(rhs);
                if rhs_is_str {
                    if let Expr::Attr(Attr::Field(name)) = lhs {
                        let n = name.clone();
                        *lhs = Expr::Attr(Attr::RefPath {
                            hops: vec![n.clone()],
                            tail: Box::new(Attr::ToString(n)),
                            role: crate::query::ast::RefRole::ProjectionOnly,
                        });
                    }
                }
                let lhs_is_str = expr_is_textual(lhs);
                if lhs_is_str {
                    if let Expr::Attr(Attr::Field(name)) = rhs {
                        let n = name.clone();
                        *rhs = Expr::Attr(Attr::RefPath {
                            hops: vec![n.clone()],
                            tail: Box::new(Attr::ToString(n)),
                            role: crate::query::ast::RefRole::ProjectionOnly,
                        });
                    }
                }
            }
        }
        // The inner query of an IN-subquery is normalized against its own alias
        // when it is parsed; the outer LHS attr is normalized here.
        Predicate::InSubquery { lhs, .. } => {
            // `x IN (SELECT @objectAddress ..)`: the bare FROM alias names the
            // object itself, i.e. its heap address (the inner side yields addresses).
            if matches!((&*lhs, alias), (Attr::Field(n), Some(al)) if n == al) {
                *lhs = Attr::ObjectAddress;
            } else {
                normalize_attr(lhs, alias);
            }
        }
        Predicate::InstanceOf(_) => {}
        // EXISTS inner is normalized when it is parsed; the outer has no alias to normalize.
        Predicate::Exists { .. } => {}
        Predicate::Bool(_) => {}
    }
}

/// Recurse into an `Expr`, normalizing all `Attr` leaves with `normalize_attr`.
pub(crate) fn normalize_expr(e: &mut Expr, alias: Option<&str>) {
    match e {
        Expr::Attr(a) => normalize_attr(a, alias),
        Expr::Lit(_) => {}
        Expr::Binary { lhs, rhs, .. } => {
            normalize_expr(lhs, alias);
            normalize_expr(rhs, alias);
        }
        Expr::Unary { arg, .. } => normalize_expr(arg, alias),
        Expr::Method {
            receiver,
            name,
            args,
        } => {
            // Lower `e.getKey()` / `e.getValue()` (zero-arg) to a one-hop RefPath so
            // they reuse the RefWalk late-resolution pipeline exactly like
            // `s.value.@length`. MAT reflects into a live Map.Entry; our static
            // analog follows the backing `key`/`value` reference field one hop and
            // projects the resolved object's ADDRESS (identity) via `project_tail`.
            // Only the exact zero-arg getKey/getValue forms with a bare-alias field
            // receiver lower; every other method stays an `Expr::Method` and flows
            // through the existing scan-time `dispatch_method`/`emulate_jvm_method`.
            let hop_field = match name.as_str() {
                "getKey" => Some("key"),
                "getValue" => Some("value"),
                _ => None,
            };
            if let (Some(field), true, Expr::Attr(Attr::Field(recv))) =
                (hop_field, args.is_empty(), receiver.as_ref())
            {
                // Build hops carrying the receiver alias first (mirrors how a RefPath
                // built during parse carries the alias until `normalize_attr` strips
                // it). `recv` here is the bare receiver token (the FROM alias).
                let mut new_attr = Attr::RefPath {
                    hops: vec![recv.clone(), field.to_string()],
                    tail: Box::new(Attr::ObjectAddress),
                    role: RefRole::ProjectionOnly,
                };
                normalize_attr(&mut new_attr, alias);
                *e = Expr::Attr(new_attr);
                return;
            }
            normalize_expr(receiver, alias);
            for a in args {
                normalize_expr(a, alias);
            }
        }
        // P-08: normalize the aggregate argument so alias-prefixed attrs like
        // COUNT(s.hash) strip the alias to COUNT(hash) correctly in HAVING.
        Expr::Aggregate { arg, .. } => normalize_select_item(arg, alias),
        Expr::Case { branches, else_ } => {
            for (pred, then_expr) in branches {
                normalize_predicate(pred, alias);
                normalize_expr(then_expr, alias);
            }
            if let Some(e) = else_ {
                normalize_expr(e, alias);
            }
        }
        Expr::Coalesce(args) => {
            for arg in args {
                normalize_expr(arg, alias);
            }
        }
        Expr::NullIf { lhs, rhs } => {
            normalize_expr(lhs, alias);
            normalize_expr(rhs, alias);
        }
        Expr::Cast { expr, .. } => {
            normalize_expr(expr, alias);
        }
    }
}

/// Rewrite a single `Attr::Field` into a `RefPath` when it is a multi-segment
/// reference path. Non-field attrs and single-segment fields are left as-is.
fn normalize_attr(a: &mut Attr, alias: Option<&str>) {
    // A `RefPath` built by `at_attr` (e.g. `s.value.@length`) carries its prefix
    // segments raw in `hops`, still including the leading FROM alias. Strip that
    // alias here now that it is known; a bare alias-only prefix (already filtered
    // in `at_attr`) never reaches this arm. If, after stripping, no hops remain,
    // the whole thing was just `alias.@attr` — collapse to the bare tail attr.
    if let Attr::RefPath { hops, tail, role } = a {
        if hops.first().map(String::as_str) == Some(SELF_HOP) {
            hops.remove(0);
        } else if let Some(al) = alias {
            if hops.first().map(String::as_str) == Some(al) {
                hops.remove(0);
            } else if !hops.is_empty() && *role == RefRole::ProjectionOnly {
                // leading hop is not our own alias: a foreign head (correlation marker).
                // A path that was already resolved against the alias (role set by a
                // later pass) is left alone, so normalizing twice is harmless.
                *role = RefRole::ForeignHead;
            }
        }
        if hops.is_empty() {
            *a = (**tail).clone();
        } else {
            // Recurse into the tail so a nested dotted-field tail is normalized too.
            let _ = role; // role is preserved as-is (planner may refine it).
            // A `ToString` tail is the already-lowered text of the path's last hop; lowering
            // it again would nest a second path inside it.
            if !matches!(tail.as_ref(), Attr::ToString(_)) {
                normalize_attr(tail, alias);
            }
        }
        return;
    }
    // ArrayIndex: normalize the base attr and the index expression.
    if let Attr::ArrayIndex { base, index } = a {
        normalize_attr(base, alias);
        normalize_expr(index, alias);
        return;
    }
    // ArraySlice: normalize the base attr and optional start/end expressions.
    if let Attr::ArraySlice { base, start, end } = a {
        normalize_attr(base, alias);
        if let Some(s) = start {
            normalize_expr(s, alias);
        }
        if let Some(e) = end {
            normalize_expr(e, alias);
        }
        return;
    }
    if let Attr::ToString(arg) = a {
        if let Some(path) = tostring_path(arg, alias) {
            *a = path;
        }
        return;
    }
    let Attr::Field(name) = a else { return };
    if !name.contains('.') {
        return;
    }
    // Strip a leading `<alias>.` — the alias is the FROM object, not a hop.
    // P-05: strip only at a dot boundary to avoid matching "a" as prefix of "ab.c".
    let stripped: &str = match alias {
        Some(al) => {
            let prefix = format!("{al}.");
            name.strip_prefix(prefix.as_str()).unwrap_or(name)
        }
        None => name.as_str(),
    };
    let segs: Vec<&str> = stripped.split('.').collect();
    if segs.len() < 2 {
        // Single segment after alias-strip: a plain field. Replace the text with
        // the stripped form so `x.name` becomes `Field("name")`.
        *a = Attr::Field(stripped.to_string());
        return;
    }
    let (tail, hops) = segs.split_last().unwrap();
    // Was our own alias stripped? If an alias is known and the name did not start
    // with it, the leading segment is a foreign head (see `RefRole::ForeignHead`).
    let foreign = alias.is_some_and(|al| !name.starts_with(&format!("{al}.")));
    *a = Attr::RefPath {
        hops: hops.iter().map(|s| s.to_string()).collect(),
        tail: Box::new(Attr::Field((*tail).to_string())),
        role: if foreign {
            RefRole::ForeignHead
        } else {
            RefRole::ProjectionOnly
        },
    };
}

fn reserved_ident<'a, I>() -> impl Parser<'a, I, String, extra::Err<Rich<'a, Token>>> + Clone
where
    I: ValueInput<'a, Token = Token, Span = SimpleSpan>,
{
    select! { Token::Ident(s) if is_reserved(&s) => s }
}

/// Clause/grammar keywords that open or structure a query but are not reserved
/// words in predicate position. `classof` lives in [`FUNCS`] (projection form).
pub const KEYWORDS: &[&str] = &["SELECT", "DISTINCT", "FROM"];

/// Words reserved in predicate/clause position (`is_reserved`'s source set).
pub const RESERVED: &[&str] = &[
    "WHERE",
    "LIMIT",
    "OFFSET",
    "UNION",
    "AND",
    "OR",
    "NOT",
    "LIKE",
    "INSTANCEOF",
    "IN",
    "ORDER",
    "BY",
    "ASC",
    "DESC",
    // MAT no-op keyword; blocked from alias/completion slots.
    "OBJECTS",
    // Collection-entry iteration keyword.
    "ENTRIES",
    // Column-alias / retained-set modifier keywords.
    "AS",
    // Note: RETAINED is NOT in this list — it is context-sensitive.
    // `AS RETAINED SET` is the retained-set modifier; `AS retained` is a valid alias.
    "SET",
    // Grouping keywords.
    "GROUP",
    "HAVING",
    // CASE WHEN expression keywords.
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    // BETWEEN predicate keyword.
    "BETWEEN",
    // Scalar function keywords.
    "COALESCE",
    "NULLIF",
    // Subquery existence predicate.
    "EXISTS",
    // IS NULL / IS NOT NULL sugar keywords.
    "IS",
    "NULL",
    // Set operation keywords.
    "INTERSECT",
    "EXCEPT",
    // UNION ALL modifier.
    "ALL",
    // JOIN keywords.
    "JOIN",
    "INNER",
    "LEFT",
    "OUTER",
    "ON",
    // Common-table-expression keyword (query start).
    "WITH",
    // Inline-literal-row source keyword (`FROM (VALUES …) AS t(cols)`).
    "VALUES",
    // Boolean literals.
    "TRUE",
    "FALSE",
];

/// Aggregate function names (`agg_func`'s source set), upper-cased.
pub const AGG_FUNCS: &[&str] = &[
    "COUNT",
    "SUM",
    "MIN",
    "MAX",
    "AVG",
    "STDDEV",
    "PERCENTILE",
    "MEDIAN",
];

/// Built-in scalar/graph function names used in SELECT/predicate position.
/// Source of truth for REPL completion; matches the `dom_fn` / `path` / `classof`
/// parser arms so completions can never drift from the grammar.
pub const FUNCS: &[&str] = &[
    "classof",
    "CLASS_NAME",
    "toString",
    "jsonify",
    "toHex",
    "path",
    "dominators",
    "pathToRoot",
    "dominatorof",
    // SQL-style string functions (also available as method-call syntax).
    "LOWER",
    "UPPER",
    "TRIM",
    "LTRIM",
    "RTRIM",
    "LENGTH",
    "SUBSTR",
    "SUBSTRING",
    "CONCAT",
    "REPLACE",
    // SQL-style cast: CAST(expr AS INT|FLOAT|STRING|BOOL).
    "CAST",
];

/// Supported method-call names for `receiver.name(args)` dispatch. Single source
/// of truth shared by the plan-time validator and the REPL completer, so
/// completions never drift from the dispatcher. `get(n)` is included here and
/// gated at plan time by `plan_query_with_opts` (requires --collections).
pub const METHODS: &[&str] = &[
    "startsWith",
    "endsWith",
    "length",
    "size",
    "get",
    "getKey",
    "getValue",
    "equals",
    "contains",
    "intValue",
    "longValue",
    "shortValue",
    "byteValue",
    "floatValue",
    "doubleValue",
    "booleanValue",
    "charValue",
    "toString",
    "getName",
    "getObjectAddress",
    "getObjectId",
    "getUsedHeapSize",
    "getRetainedHeapSize",
    "getClazz",
    // String-manipulation methods (also reachable via SQL-style function syntax).
    "lower",
    "upper",
    "trim",
    "ltrim",
    "rtrim",
    "strlen", // SQL LENGTH(expr) → char count of a string expression result
    "substr",
    "concat",
    "replace",
];

/// `@`-prefixed built-in attribute names (matching the `attr` parser's arms),
/// including the leading `@` so they can be offered as completions directly.
pub const ATTRIBUTES: &[&str] = &[
    "@objectId",
    "@index",
    "@objectAddress",
    "@usedHeapSize",
    "@retainedHeapSize",
    "@displayName",
    "@class",
    "@name",
    "@valueString",
    "@displayString",
    "@length",
    "@inbounds",
    "@outbounds",
    "@valueArray",
    "@referenceArray",
    "@GCRoots",
    "@GCRootInfo",
    "@info",
    "@root",
    "@category",
    "@dominatorClass",
    "@dominatorDepth",
    "@superclass",
    "@collectionSize",
    "@fillRatio",
];

/// The union of every completion-candidate slice the parser exposes. The
/// context-aware REPL completer draws from the individual slices directly; this
/// helper exists so a test can assert the slices stay collectively exhaustive
/// and mutually disjoint (the single point of truth for keyword knowledge).
#[cfg(test)]
pub fn completion_words() -> Vec<&'static str> {
    KEYWORDS
        .iter()
        .chain(RESERVED.iter())
        .chain(AGG_FUNCS.iter())
        .chain(ATTRIBUTES.iter())
        .chain(FUNCS.iter())
        .copied()
        .collect()
}

fn agg_func(s: &str) -> Option<AggFunc> {
    match () {
        _ if s.eq_ignore_ascii_case("COUNT") => Some(AggFunc::Count),
        _ if s.eq_ignore_ascii_case("SUM") => Some(AggFunc::Sum),
        _ if s.eq_ignore_ascii_case("MIN") => Some(AggFunc::Min),
        _ if s.eq_ignore_ascii_case("MAX") => Some(AggFunc::Max),
        _ if s.eq_ignore_ascii_case("AVG") => Some(AggFunc::Avg),
        _ if s.eq_ignore_ascii_case("STDDEV") => Some(AggFunc::Stddev),
        _ if s.eq_ignore_ascii_case("MEDIAN") => Some(AggFunc::Median),
        _ => None,
    }
}

fn is_reserved(s: &str) -> bool {
    RESERVED.iter().any(|k| s.eq_ignore_ascii_case(k))
}

/// 1-based (line, column) of a byte offset within `src`, for compact error
/// messages. A byte offset at or past `src.len()` reports the position just
/// past the last character.
fn line_col(src: &str, byte_offset: usize) -> (usize, usize) {
    let capped = byte_offset.min(src.len());
    let mut line = 1;
    let mut col = 1;
    for (i, ch) in src.char_indices() {
        if i >= capped {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// Standard iterative Levenshtein edit distance over ASCII byte slices. Small
/// inputs only (keyword-length tokens), so the O(n*m) DP is negligible.
fn lev(a: &str, b: &str) -> usize {
    let a = a.as_bytes();
    let b = b.as_bytes();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// Nearest candidate (edit distance <= 2, ASCII-case-insensitive) to `token`,
/// used to append a "did you mean" hint to compact parse errors. Returns the
/// candidate in its canonical casing.
fn did_you_mean<'a>(token: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let t = token.to_ascii_lowercase();
    candidates
        .into_iter()
        .map(|c| (c, lev(&t, &c.to_ascii_lowercase())))
        .filter(|(_, d)| *d <= 2)
        .min_by_key(|(_, d)| *d)
        .map(|(c, _)| c.to_string())
}

/// The nearest keyword/function to an unexpected identifier `found`, if any.
/// Shared by the plain [`compact_error`] message and the ariadne
/// [`parse_or_report`] caret diagnostic so both surface the same suggestion.
fn suggest_for_found(found: Option<&Token>) -> Option<String> {
    match found {
        Some(Token::Ident(s)) => did_you_mean(
            s,
            KEYWORDS
                .iter()
                .chain(RESERVED.iter())
                .chain(AGG_FUNCS.iter())
                .chain(FUNCS.iter())
                .copied(),
        )
        // A suggestion that just echoes the token back (it already IS a keyword,
        // e.g. `BY` after a swallowed `GROUP`) is noise, not help — drop it.
        .filter(|s| !s.eq_ignore_ascii_case(found_ident_or_empty(found))),
        _ => None,
    }
}

/// The identifier text of `found` if it is `Token::Ident`, else `""`. Helper for
/// suppressing self-echoing suggestions in [`suggest_for_found`].
fn found_ident_or_empty(found: Option<&Token>) -> &str {
    match found {
        Some(Token::Ident(s)) => s,
        _ => "",
    }
}

/// A hint for an `unexpected LParen` error: when a call like `SUMM(...)` names a
/// function that doesn't exist, chumsky reports the `(` (the ident was consumed
/// as a bare field), which points a caret at the paren rather than the real
/// mistake. This looks back from the `(` at byte offset `lparen` for the callee
/// identifier and, if it is a near-miss for a known function/aggregate, returns
/// the intended name. Only known callables are candidates, so a valid call like
/// `COUNT(` never triggers it.
fn unknown_call_hint(src: &str, lparen: usize) -> Option<String> {
    let callee = call_name_before_lparen(src, lparen)?;
    // Don't suggest for a name that is already a valid callable.
    let is_known = |name: &str| {
        AGG_FUNCS
            .iter()
            .chain(FUNCS.iter())
            .chain(METHODS.iter())
            .any(|k| k.eq_ignore_ascii_case(name))
    };
    if is_known(callee) {
        return None;
    }
    did_you_mean(callee, AGG_FUNCS.iter().chain(FUNCS.iter()).copied())
}

fn call_name_before_lparen(src: &str, lparen: usize) -> Option<&str> {
    let before = &src[..lparen];
    let trimmed = before.trim_end();
    let start = trimmed
        .rfind(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .map(|i| i + 1)
        .unwrap_or(0);
    let callee = &trimmed[start..];
    if callee.is_empty() {
        None
    } else {
        Some(callee)
    }
}

fn unsupported_call_hint(_src: &str, _lparen: usize) -> Option<String> {
    None
}

/// An actionable message for an empty or whitespace-only query, replacing the
/// cryptic "unexpected end of input" a blank string would otherwise produce.
/// Returns `None` for any non-blank input so the normal parse path runs.
fn blank_query_message(src: &str) -> Option<String> {
    if src.trim().is_empty() {
        return Some("empty query — supply OQL, e.g. `SELECT * FROM java.lang.String`".to_string());
    }
    None
}

/// A hint to append to an end-of-input parse error: if the source looks like a
/// `SELECT ...` with no `FROM` clause, the most likely mistake is a missing
/// FROM. Word-boundary, case-insensitive so `fromage` or `selection` don't
/// trigger it. Returns `None` when a FROM is present (or there is no SELECT).
fn missing_from_hint(src: &str) -> Option<&'static str> {
    let low = src.to_ascii_lowercase();
    let has_kw = |kw: &str| {
        low.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|w| w == kw)
    };
    if has_kw("select") && !has_kw("from") {
        Some("a query needs a `FROM <class>` clause (e.g. `SELECT * FROM java.lang.String`)")
    } else {
        None
    }
}

/// A hint for an `unexpected Eq` error caused by a `==` operator: OQL equality
/// is a single `=`, so `==` lexes as two `Eq` tokens and the second one is
/// unexpected. Given the byte offset of that second `=`, confirm a `=`
/// immediately precedes it (ignoring nothing — they are adjacent) and return the
/// hint. Returns `None` for a lone `=`.
fn double_eq_hint(src: &str, eq_offset: usize) -> Option<&'static str> {
    let before = src.get(..eq_offset)?;
    if before.ends_with('=') {
        Some("use `=` for equality (OQL has no `==`)")
    } else {
        None
    }
}

/// Detect `ORDER BY COUNT(` / `ORDER BY SUM(` etc. — aggregate expressions are
/// not valid ORDER BY keys (use a column alias instead).
/// Returns an actionable hint when the token before the `(` is an agg function
/// name and `ORDER BY` appears before it in the source.
fn order_by_aggregate_hint(src: &str, lparen_offset: usize) -> Option<&'static str> {
    let before = src[..lparen_offset].trim_end();
    // Last word before the `(`
    let last_word = before.split_whitespace().next_back()?;
    let is_agg = AGG_FUNCS.iter().any(|&f| f.eq_ignore_ascii_case(last_word));
    if !is_agg {
        return None;
    }
    // Check that ORDER BY appears somewhere before
    let upper = src[..lparen_offset].to_ascii_uppercase();
    if !upper.contains("ORDER") || !upper.contains("BY") {
        return None;
    }
    Some(
        "aggregate functions are not valid ORDER BY keys; \
         use a column alias instead (e.g. `COUNT(*) AS n … ORDER BY n DESC`)",
    )
}

/// A hint for an error following `ORDER` when the `BY` keyword is missing
/// (`ORDER <key>` instead of `ORDER BY <key>`). Word-boundary, case-insensitive
/// so `reorder` doesn't trigger it. Returns `None` when `ORDER` is absent or is
/// correctly followed by `BY`.
fn missing_by_hint(src: &str) -> Option<&'static str> {
    let words: Vec<String> = src
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase())
        .collect();
    let it = words.iter().enumerate();
    for (i, w) in it {
        if w == "order" && words.get(i + 1).map(String::as_str) != Some("by") {
            return Some(
                "`ORDER` must be followed by `BY` (e.g. `ORDER BY @retainedHeapSize DESC`)",
            );
        }
    }
    None
}

// ── Error detail infrastructure ──────────────────────────────────────────────

/// Full structured error information for one chumsky `Rich` error.
/// Produced by [`build_error_detail`] and consumed by both
/// [`compact_error`] (inline, single-line) and [`parse_or_report_with_context`]
/// (ariadne caret with note/help blocks).
struct ErrorDetail {
    /// Main error message (e.g. "unexpected ',' — expected an expression").
    message: String,
    /// Additional context rendered as ariadne `with_note` or inline `(note: …)`.
    note: Option<String>,
    /// Suggested fix rendered as ariadne `with_help` or inline `(help: …)`.
    help: Option<String>,
}

/// Build a human-readable "expected …" fragment from a chumsky error's expected
/// patterns.  Prefers labels (e.g. "a WHERE predicate", "an expression") over
/// raw token names.  Returns `None` when the expected set is empty.
fn describe_expected(e: &Rich<'_, Token>) -> Option<String> {
    let mut labels: Vec<&str> = Vec::new();
    let mut tok_names: Vec<String> = Vec::new();
    for pat in e.expected() {
        match pat {
            chumsky::error::RichPattern::Label(s) => {
                if !labels.contains(&s.as_ref()) {
                    labels.push(s);
                }
            }
            chumsky::error::RichPattern::Token(t) => {
                let name = token_display(t);
                if !tok_names.contains(&name) {
                    tok_names.push(name);
                }
            }
            _ => {}
        }
    }
    if !labels.is_empty() {
        let best = labels.first().unwrap();
        let article = if best.starts_with(|c: char| "aeiouAEIOU".contains(c)) {
            "an"
        } else {
            "a"
        };
        return Some(format!("expected {article} {best}"));
    }
    if !tok_names.is_empty() && tok_names.len() <= 4 {
        return Some(format!("expected {}", tok_names.join(", ")));
    }
    None
}

/// Produce a context-aware `note` when the expected-description mentions a
/// grammar position for which we can offer concrete guidance.
fn context_note_for_expected(exp: &str, ctx: &ParseContext<'_>) -> Option<String> {
    if exp.contains("class name") {
        if !ctx.class_names.is_empty() {
            let preview: Vec<&str> = ctx.class_names.iter().take(5).map(String::as_str).collect();
            let more = if ctx.class_names.len() > 5 {
                format!(", … ({} total)", ctx.class_names.len())
            } else {
                String::new()
            };
            return Some(format!(
                "available classes include: {}{}",
                preview.join(", "),
                more
            ));
        }
        return Some(
            "class names have the form `com.example.MyClass` (use dots, not slashes)".into(),
        );
    }
    if exp.contains("attribute") {
        let preview = &ATTRIBUTES[..ATTRIBUTES.len().min(6)];
        return Some(format!("available attributes: {}", preview.join(", ")));
    }
    if exp.contains("WHERE predicate")
        || exp.contains("HAVING predicate")
        || exp.contains("CASE predicate")
    {
        return Some(
            "a predicate is a boolean condition, e.g. `@usedHeapSize > 1024` or `s.value LIKE \"hello.*\"`".into(),
        );
    }
    if exp.contains("GROUP BY expression") || exp.contains("ORDER BY column") {
        return Some(
            "valid column references: an @attribute, a field name, or a SELECT alias".into(),
        );
    }
    None
}

/// Produce a context-aware `help` (suggested fix) for a given expected fragment.
fn context_help_for_expected(exp: &str, ctx: &ParseContext<'_>) -> Option<String> {
    if exp.contains("expression") {
        let agg_sample = AGG_FUNCS[..AGG_FUNCS.len().min(4)].join(", ");
        let fn_sample: Vec<&str> = FUNCS.iter().copied().take(4).collect();
        return Some(format!(
            "valid expressions include: @attributes, field names, functions ({}, …), aggregates ({}, …)",
            fn_sample.join(", "),
            agg_sample
        ));
    }
    if exp.contains("class name") && !ctx.class_names.is_empty() {
        let example = &ctx.class_names[0];
        return Some(format!("try: `SELECT * FROM {example}`"));
    }
    None
}

/// Build structured error detail for one chumsky error, incorporating
/// context-aware notes/help when `ctx` carries database information.
///
/// Single source of truth for all OQL parse-error messages; both
/// [`compact_error`] and [`parse_or_report_with_context`] delegate here.
fn build_error_detail(src: &str, e: &Rich<'_, Token>, ctx: &ParseContext<'_>) -> ErrorDetail {
    // 1. Custom errors — surface verbatim.
    if let chumsky::error::RichReason::Custom(msg) = e.reason() {
        return ErrorDetail {
            message: msg.clone(),
            note: None,
            help: None,
        };
    }

    // 2. Build the "unexpected <found>" base.
    let found = e
        .found()
        .map(token_display)
        .unwrap_or_else(|| "end of input".to_string());
    let span = *e.span();
    let message: String;
    let mut note: Option<String> = None;
    let mut help: Option<String> = None;

    // 3. End-of-input path.
    if e.found().is_none() {
        if let Some(hint) = missing_from_hint(src) {
            if !ctx.class_names.is_empty() {
                let example = &ctx.class_names[0];
                message = format!("unexpected {found} — a query needs a `FROM <class>` clause");
                help = Some(format!(
                    "try: `SELECT * FROM {example}` (or another class from your heap dump)"
                ));
            } else {
                message = format!("unexpected {found} — {hint}");
            }
        } else if let Some(exp) = describe_expected(e) {
            note = context_note_for_expected(&exp, ctx);
            message = format!("unexpected {found} — {exp}");
        } else {
            message = format!("unexpected {found}");
        }
        return ErrorDetail {
            message,
            note,
            help,
        };
    }

    // 4. ORDER <key> with no BY.
    if let Some(hint) = missing_by_hint(src) {
        return ErrorDetail {
            message: format!("unexpected {found} — {hint}"),
            note: None,
            help: None,
        };
    }

    // 5. `==` (double-equals).
    if matches!(e.found(), Some(Token::Eq)) {
        if let Some(hint) = double_eq_hint(src, span.start) {
            return ErrorDetail {
                message: format!("unexpected {found} — {hint}"),
                note: None,
                help: None,
            };
        }
    }

    // 6. Unexpected `(` — unknown function call or ORDER BY aggregate.
    if matches!(e.found(), Some(Token::LParen)) {
        if let Some(hint) = order_by_aggregate_hint(src, span.start) {
            return ErrorDetail {
                message: format!("unexpected {found} — {hint}"),
                note: None,
                help: None,
            };
        }
        if let Some(hint) = unsupported_call_hint(src, span.start) {
            return ErrorDetail {
                message: format!("unexpected {found} — {hint}"),
                note: None,
                help: None,
            };
        }
        match (unknown_call_hint(src, span.start), describe_expected(e)) {
            (Some(callee), _) => {
                return ErrorDetail {
                    message: format!("unexpected {found} — did you mean `{callee}`?"),
                    note: None,
                    help: None,
                };
            }
            (None, Some(exp)) => {
                note = context_note_for_expected(&exp, ctx);
                return ErrorDetail {
                    message: format!("unexpected {found} — {exp}"),
                    note,
                    help,
                };
            }
            (None, None) => {
                return ErrorDetail {
                    message: format!("unexpected {found}"),
                    note: None,
                    help: None,
                };
            }
        }
    }

    // 7. Generic: suggest-for-found / describe-expected fall-through.
    match (suggest_for_found(e.found()), describe_expected(e)) {
        (Some(s), _) => {
            message = format!("unexpected {found} — did you mean `{s}`?");
        }
        (None, Some(exp)) => {
            note = context_note_for_expected(&exp, ctx);
            help = context_help_for_expected(&exp, ctx);
            message = format!("unexpected {found} — {exp}");
        }
        (None, None) => {
            message = format!("unexpected {found}");
        }
    }
    ErrorDetail {
        message,
        note,
        help,
    }
}

/// Compact single-line message for one chumsky error.  Uses [`build_error_detail`]
/// for the hint chain and appends note/help inline when present.
fn compact_error(src: &str, e: &Rich<'_, Token>, ctx: &ParseContext<'_>) -> String {
    let span = *e.span();
    let (line, col) = line_col(src, span.start);
    let detail = build_error_detail(src, e, ctx);
    if matches!(e.reason(), chumsky::error::RichReason::Custom(_)) {
        return format!("{} at {line}:{col}", detail.message);
    }
    let mut out = format!("{} at {line}:{col}", detail.message);
    if let Some(n) = &detail.note {
        out.push_str(&format!(" (note: {n})"));
    }
    if let Some(h) = &detail.help {
        out.push_str(&format!(" (help: {h})"));
    }
    out
}
/// `x > (SELECT t.threshold FROM (VALUES (65536)) AS t(threshold))`: a scalar subquery over a
/// one-value `VALUES` table is that value. (Other scalar subqueries are not supported.)
fn fold_constant_scalar_subqueries(src: &str) -> std::borrow::Cow<'_, str> {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r#"(?is)\(\s*SELECT\s+[A-Za-z_][A-Za-z0-9_]*\.[A-Za-z_][A-Za-z0-9_]*\s+FROM\s*\(\s*VALUES\s*\(\s*([^(),]+?)\s*\)\s*\)\s*(?:AS\s+)?[A-Za-z_][A-Za-z0-9_]*\s*\(\s*[A-Za-z_][A-Za-z0-9_]*\s*\)\s*\)"#,
        )
        .expect("static regex")
    });
    if !re.is_match(src) {
        return src.into();
    }
    re.replace_all(src, "($1)").into_owned().into()
}

/// Rewrite `"<string>".<method>(` → `method("<string",(` so that method calls on
/// string literals are accepted without requiring a separate Dot token in the lexer.
/// Only rewrites known string methods (lower, upper, trim, etc.) to avoid false
/// positives. Operates on the raw OQL text before tokenisation.
fn rewrite_string_dot_method(src: &str) -> std::borrow::Cow<'_, str> {
    // Known zero/fixed-arg string methods that also have a SQL function form.
    const STRING_METHODS: &[&str] = &[
        "lower",
        "upper",
        "trim",
        "ltrim",
        "rtrim",
        "length",
        "strlen",
        "substr",
        "substring",
        "concat",
        "replace",
        "contains",
        "startsWith",
        "endsWith",
    ];
    // Quick scan: does the query contain any `".` sequence? If not, skip.
    if !src.contains("\".") {
        return src.into();
    }
    // Use a regex to find `"<content>".<method>(` and rewrite.
    // We only rewrite when the method name is in STRING_METHODS.
    // Pattern: `"([^"]*)"\.([A-Za-z][A-Za-z0-9_]*)\(`
    let mut result = String::with_capacity(src.len());
    let mut rest = src;
    while let Some(q_start) = rest.find('"') {
        // Find the closing quote (no escape support — matches lexer behaviour).
        if let Some(q_end_rel) = rest[q_start + 1..].find('"') {
            let q_end = q_start + 1 + q_end_rel; // index of closing quote in `rest`
            let after_q = &rest[q_end + 1..];
            // Check for `.<method>(` immediately after the closing quote.
            if let Some(after_dot) = after_q.strip_prefix('.') {
                // Extract method name: `[A-Za-z][A-Za-z0-9_]*`
                let meth_end = after_dot
                    .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .unwrap_or(after_dot.len());
                let meth = &after_dot[..meth_end];
                if !meth.is_empty() && STRING_METHODS.iter().any(|m| m.eq_ignore_ascii_case(meth)) {
                    let after_meth = &after_dot[meth_end..];
                    if let Some(after_lparen) = after_meth.strip_prefix('(') {
                        // Rewrite: `"<content>".<meth>(` → `<meth>("<content",(` or `<meth>("<content")`
                        // Push everything up to (but not including) the opening quote
                        result.push_str(&rest[..q_start]);
                        let string_content = &rest[q_start..=q_end]; // includes quotes
                        // Check if there are args: zero-arg is `)` immediately
                        if after_lparen.trim_start().starts_with(')') {
                            // Zero-arg: `"ABC".lower()` → `lower("ABC")`
                            result.push_str(meth);
                            result.push('(');
                            result.push_str(string_content);
                            result.push(')');
                            rest = after_lparen; // already past `(`
                            // Skip the `)` too
                            match rest.find(')') {
                                Some(close_pos) => rest = &rest[close_pos + 1..],
                                None => break, // P-01: malformed call — let the tokenizer error
                            }
                            continue;
                        } else {
                            // Has args: `"ABC".substr(1,3)` → `substr("ABC",1,3)`
                            result.push_str(meth);
                            result.push('(');
                            result.push_str(string_content);
                            result.push(',');
                            rest = after_lparen; // already past `(`
                            continue;
                        }
                    }
                }
            }
            // No method call — push up to and including the string literal, continue
            result.push_str(&rest[..=q_end]);
            rest = &rest[q_end + 1..];
        } else {
            // Unterminated string — let the tokenizer produce the error
            break;
        }
    }
    if result.is_empty() {
        // No rewrites happened
        src.into()
    } else {
        result.push_str(rest);
        result.into()
    }
}

// ── WITH (common table expressions) ─────────────────────────────────────────
//
// B6b: `WITH <name> AS (<query>), … <main query>` is implemented as a token-
// level pre-pass + AST desugaring: every FROM reference to a CTE name becomes
// `FromSource::Subquery(<cte body>)`, reusing the existing FROM-subquery
// machinery end-to-end. CTE bodies must be self-contained (CTE→CTE references
// and self-references are rejected). Each reference executes its own copy of
// the body (not materialised once) — correct results, simple execution.

/// True when `toks` starts with the keyword `WITH` (case-insensitive).
fn starts_with_with(toks: &[(Token, SimpleSpan)]) -> bool {
    matches!(toks.first(), Some((Token::Ident(w), _)) if w.eq_ignore_ascii_case("with"))
}

/// A split-off leading WITH clause: the `(name, body-tokens)` pairs plus the
/// remaining main-query tokens. Inner slices borrow from the input tokens.
type WithClauseSplit<'a> = Option<(
    Vec<(String, &'a [(Token, SimpleSpan)])>,
    &'a [(Token, SimpleSpan)],
)>;

/// Split a leading `WITH name AS (…), name2 AS (…)` clause off `toks`.
/// Returns `Ok(None)` when the tokens do not start with `WITH`.
/// Inner slices borrow from `toks` (no copies).
fn split_with_clause(toks: &[(Token, SimpleSpan)]) -> Result<WithClauseSplit<'_>, String> {
    if !starts_with_with(toks) {
        return Ok(None);
    }
    let mut i = 1usize; // past WITH
    let mut ctes: Vec<(String, &[(Token, SimpleSpan)])> = Vec::new();
    loop {
        // <name>
        let name = match toks.get(i) {
            Some((Token::Ident(n), _)) => n.clone(),
            Some((t, _)) => {
                return Err(format!(
                    "invalid WITH clause: expected a CTE name after WITH, found {}",
                    token_display(t)
                ));
            }
            None => return Err("invalid WITH clause: expected a CTE name after WITH".to_string()),
        };
        i += 1;
        // AS
        match toks.get(i) {
            Some((Token::Ident(a), _)) if a.eq_ignore_ascii_case("as") => i += 1,
            _ => {
                return Err(format!(
                    "invalid WITH clause: expected AS after CTE name '{name}' \
                     (usage: WITH {name} AS (SELECT ...))"
                ));
            }
        }
        // ( … ) — scan to the matching paren. String/char literals are single
        // tokens, so parens inside them cannot unbalance the count.
        let open = match toks.get(i) {
            Some((Token::LParen, _)) => i,
            _ => {
                return Err(format!(
                    "invalid WITH clause: expected '(' after 'AS {name}' \
                     (usage: WITH {name} AS (SELECT ...))"
                ));
            }
        };
        let mut depth = 0usize;
        let mut j = open;
        while j < toks.len() {
            match toks[j].0 {
                Token::LParen => depth += 1,
                Token::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        if j >= toks.len() || depth != 0 {
            return Err(format!(
                "invalid WITH clause: unbalanced '(' in the body of CTE '{name}'"
            ));
        }
        ctes.push((name, &toks[open + 1..j]));
        i = j + 1;
        // Comma → another CTE; anything else → the main query begins.
        match toks.get(i) {
            Some((Token::Comma, _)) => {
                i += 1;
                continue;
            }
            _ => break,
        }
    }
    let main = &toks[i..];
    if main.is_empty() {
        return Err(
            "invalid WITH clause: missing the main query after the CTE list \
             (usage: WITH t AS (SELECT ...) SELECT ... FROM t)"
                .to_string(),
        );
    }
    Ok(Some((ctes, main)))
}

/// Substitute FROM references to `ctes` inside `q` (primary FROM, nested
/// subqueries, UNION branches). A reference without an explicit alias keeps
/// the CTE name as the alias so `SELECT big.id FROM big` resolves.
/// `FROM <cte>`: the query was normalized before the CTE name was known, so a column read
/// as `x.q` / `x.n = "w"` still carries the CTE name as a leading hop. Drop that head, so
/// the column reads like it would over `FROM (<subquery>) x`.
fn strip_head_alias(q: &mut Query, alias: &str) {
    let mut f = |a: &Attr| -> Option<Expr> {
        match a {
            Attr::Field(n) => n
                .strip_prefix(&format!("{alias}."))
                .map(|rest| Expr::Attr(Attr::Field(rest.to_string()))),
            Attr::RefPath { hops, tail, role } if hops.first().is_some_and(|h| h == alias) => {
                let rest: Vec<String> = hops[1..].to_vec();
                if rest.is_empty() {
                    return Some(Expr::Attr(match tail.as_ref() {
                        Attr::ToString(t) => Attr::RefPath {
                            hops: vec![t.clone()],
                            tail: Box::new(Attr::ToString(t.clone())),
                            role: *role,
                        },
                        other => other.clone(),
                    }));
                }
                Some(Expr::Attr(Attr::RefPath {
                    hops: rest,
                    tail: tail.clone(),
                    role: *role,
                }))
            }
            _ => None,
        }
    };
    for it in q.select.iter_mut() {
        wl_map_item(it, &mut f);
    }
    if let Some(w) = q.where_.as_mut() {
        wl_map_pred(w, &mut f);
    }
    if let Some(h) = q.having.as_mut() {
        wl_map_pred(h, &mut f);
    }
    if let Some(ob) = q.order_by.as_mut() {
        for (e, _) in ob.keys.iter_mut() {
            wl_map_expr(e, &mut f);
        }
    }
    for e in q.group_by.iter_mut() {
        wl_map_expr(e, &mut f);
    }
}

fn substitute_ctes(q: &mut Query, ctes: &[Cte]) {
    match &mut q.from {
        FromSource::Class(spec) if !spec.instanceof && !spec.is_regex => {
            if let Some(cte) = ctes
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(&spec.class_name))
            {
                let named_here = q.alias.is_none();
                if named_here {
                    q.alias = Some(cte.name.clone());
                }
                let body = cte.query.clone();
                q.from = FromSource::Subquery(Box::new(body));
                // The query was normalized while the CTE name was still unknown, so
                // `COUNT(x.q)` kept its `x.` qualifier and read NULL.
                if named_here {
                    strip_head_alias(q, &cte.name);
                }
            }
        }
        FromSource::Subquery(inner) => substitute_ctes(inner.as_mut(), ctes),
        _ => {}
    }
    // A CTE is visible in every nested query: `x IN (SELECT .. FROM cte)`,
    // `EXISTS (SELECT .. FROM cte)` (WHERE, HAVING, aggregate FILTER) and
    // `JOIN (SELECT .. FROM cte) AS t`. Without this the name was looked up as a
    // heap class, found nothing, and the subquery silently came back empty.
    if let Some(w) = q.where_.as_mut() {
        substitute_ctes_in_pred(w, ctes);
    }
    if let Some(h) = q.having.as_mut() {
        substitute_ctes_in_pred(h, ctes);
    }
    for it in q.select.iter_mut() {
        if let SelectItem::Aggregate {
            filter: Some(f), ..
        } = it
        {
            substitute_ctes_in_pred(f, ctes);
        }
    }
    for j in q.joins.iter_mut() {
        if let JoinSource::Subquery { query, .. } = &mut j.source {
            substitute_ctes(query.as_mut(), ctes);
        }
    }
    for b in q.union_branches.iter_mut() {
        substitute_ctes(b, ctes);
    }
    for b in q.intersect_branches.iter_mut() {
        substitute_ctes(b, ctes);
    }
    for b in q.except_branches.iter_mut() {
        substitute_ctes(b, ctes);
    }
}

/// [`substitute_ctes`] for the subqueries inside a predicate tree.
fn substitute_ctes_in_pred(p: &mut Predicate, ctes: &[Cte]) {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            substitute_ctes_in_pred(a, ctes);
            substitute_ctes_in_pred(b, ctes);
        }
        Predicate::Not(a) => substitute_ctes_in_pred(a, ctes),
        Predicate::InSubquery { inner, .. } | Predicate::Exists { inner, .. } => {
            substitute_ctes(inner.as_mut(), ctes)
        }
        Predicate::Compare { .. } | Predicate::InstanceOf(_) | Predicate::Bool(_) => {}
    }
}

/// True when any FROM in `q` (or nested subqueries / UNION branches) is a
/// plain class reference to `name` — used to detect recursive CTEs after the
/// earlier-CTE substitution pass.
fn from_references_name(q: &Query, name: &str) -> bool {
    let from_matches = match &q.from {
        FromSource::Class(spec) => {
            !spec.instanceof && !spec.is_regex && spec.class_name.eq_ignore_ascii_case(name)
        }
        FromSource::Subquery(inner) => from_references_name(inner, name),
        _ => false,
    };
    from_matches
        || q.union_branches
            .iter()
            .chain(q.intersect_branches.iter())
            .chain(q.except_branches.iter())
            .any(|b| from_references_name(b, name))
}

/// Parse a token slice, recursively handling a leading WITH clause.
/// CTE bodies may themselves start with WITH (nested WITH inside parens).
fn parse_tokens(
    toks: &[(Token, SimpleSpan)],
    src: &str,
    ctx: &ParseContext<'_>,
) -> Result<Query, String> {
    let mut q = parse_tokens_raw(toks, src, ctx)?;
    promote_text_receivers(&mut q);
    hoist_alias_order_keys(&mut q)?;
    crate::query::plan::normalize_late_leaves(&mut q);
    Ok(q)
}

fn parse_tokens_raw(
    toks: &[(Token, SimpleSpan)],
    src: &str,
    ctx: &ParseContext<'_>,
) -> Result<Query, String> {
    let Some((cte_parts, main_toks)) = split_with_clause(toks)? else {
        let eoi: SimpleSpan = (src.len()..src.len()).into();
        let stream = Stream::from_iter(toks.to_vec()).map(eoi, |(t, s)| (t, s));
        return parser().parse(stream).into_result().map_err(|errs| {
            errs.iter()
                .map(|e| compact_error(src, e, ctx))
                .collect::<Vec<_>>()
                .join("; ")
        });
    };
    let mut ctes: Vec<Cte> = Vec::new();
    for (name, inner) in cte_parts {
        if ctes.iter().any(|c| c.name.eq_ignore_ascii_case(&name)) {
            return Err(format!(
                "duplicate CTE name '{name}' in the WITH clause (names must be unique)"
            ));
        }
        let mut body = parse_tokens(inner, src, ctx)?;
        // Chained CTEs (a CTE referencing an earlier CTE) would desugar into a
        // subquery nested inside a subquery, which the planner rejects
        // (single-level FROM-subquery support). Fail here with a CTE-specific
        // message instead of the confusing nested-subquery plan error.
        if ctes.iter().any(|c| from_references_name(&body, &c.name)) {
            let earlier: Vec<&str> = ctes.iter().map(|c| c.name.as_str()).collect();
            return Err(format!(
                "CTE '{name}' references another CTE ({earlier:?}) — chained CTEs are not \
                 supported (they would nest subqueries beyond one level); inline the \
                 earlier CTE's SELECT directly in {name}'s FROM"
            ));
        }
        substitute_ctes(&mut body, &ctes);
        if from_references_name(&body, &name) {
            return Err(format!(
                "recursive CTE '{name}' is not supported — a CTE cannot reference itself \
                 (only earlier CTEs in the same WITH clause are visible)"
            ));
        }
        ctes.push(Cte { name, query: body });
    }
    // Raw parse: the caller normalizes (and join-lifts) AFTER the CTE references
    // are substituted, so `FROM x JOIN …` lifts over the CTE body, not the name.
    let mut main = parse_tokens_raw(main_toks, src, ctx)?;
    substitute_ctes(&mut main, &ctes);
    main.ctes = ctes;
    Ok(main)
}

/// Tokenize (logos) → chumsky parse, returning a compact single-line message
/// `unexpected <found> at <line>:<col>` (or the tokenizer's offset message) on
/// failure. Backs [`parse`]; [`parse_or_report`] renders errors differently.
fn parse_internal(src: &str) -> Result<Query, String> {
    if let Some(msg) = blank_query_message(src) {
        return Err(msg);
    }
    let src = fold_constant_scalar_subqueries(src);
    let src = rewrite_string_dot_method(&src);
    let src = src.as_ref();
    let toks = tokenize_spanned(src)?;
    parse_tokens(&toks, src, &ParseContext::empty())
}

/// Production parse: chumsky over logos tokens. Returns a [`QueryError`] whose
/// message is a compact single-line description (no caret art) for programmatic
/// callers and tests. Production CLI/REPL paths use [`parse_or_report`] instead
/// for caret diagnostics, so this is currently reached only from tests.
#[allow(dead_code)]
pub fn parse(src: &str) -> Result<Query, QueryError> {
    parse_internal(src).map_err(QueryError)
}

// ── ParseContext ──────────────────────────────────────────────────────────────

/// Optional database context supplied to the parser entry points that produce
/// user-facing diagnostics.  When present, error messages and hints can be
/// personalised with actual class names from the loaded heap dump.
///
/// Pass [`ParseContext::empty()`] when no database is available (tests, the
/// compact `parse()` path, pre-heap-load validation).
pub struct ParseContext<'a> {
    /// All class names known to the loaded heap dump, e.g.
    /// `["java.lang.String", "java.lang.Object", …]`.
    /// Used to generate concrete `FROM` examples in error messages.
    /// Empty slice = no database context available.
    pub class_names: &'a [String],
}

impl<'a> ParseContext<'a> {
    /// A context with no database information — produces generic messages
    /// identical to the pre-context behaviour.
    pub const fn empty() -> Self {
        ParseContext { class_names: &[] }
    }
}

impl Default for ParseContext<'_> {
    fn default() -> Self {
        Self::empty()
    }
}

/// Parse with ariadne diagnostics, using no database context.
/// Callers that have a loaded heap dump should use
/// [`parse_or_report_with_context`] instead.
pub fn parse_or_report(src: &str) -> Result<Query, String> {
    parse_or_report_with_context(src, &ParseContext::empty())
}

/// Parse and return either the [`Query`] or a rendered ariadne diagnostic
/// (caret + red underline, optional note/help blocks) for CLI/REPL display.
///
/// `ctx` provides optional database context used to personalise error messages
/// with actual class names.  Pass [`ParseContext::empty()`] when unavailable.
pub fn parse_or_report_with_context(src: &str, ctx: &ParseContext<'_>) -> Result<Query, String> {
    parse_diagnostics(src, ctx).map_err(|diags| {
        diags
            .iter()
            .map(|d| d.rendered.clone().unwrap_or_else(|| d.message.clone()))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

/// One structured parse diagnostic. `rendered` is the ariadne caret rendering
/// (CLI/REPL display); `message`/`note`/`help` and the 1-based `line`/`column`
/// are plain text for machine consumers (HTTP JSON). Errors without a source
/// span (blank query, tokenizer, WITH structure) have no position.
#[derive(Debug, Clone)]
pub struct ParseDiagnostic {
    pub message: String,
    pub note: Option<String>,
    pub help: Option<String>,
    /// Byte offsets into the (possibly rewritten) query text.
    pub span: Option<(usize, usize)>,
    pub line: Option<usize>,
    pub column: Option<usize>,
    /// Ariadne-rendered diagnostic (contains box-drawing characters).
    pub rendered: Option<String>,
}

/// Parse `src`, returning structured diagnostics on failure. This is the single
/// implementation behind [`parse_or_report_with_context`].
pub fn parse_diagnostics(src: &str, ctx: &ParseContext<'_>) -> Result<Query, Vec<ParseDiagnostic>> {
    let plain = |message: String| ParseDiagnostic {
        message,
        note: None,
        help: None,
        span: None,
        line: None,
        column: None,
        rendered: None,
    };
    // Blank-query fast-path, with context-aware example class if available.
    if src.trim().is_empty() {
        let msg = if !ctx.class_names.is_empty() {
            let example = &ctx.class_names[0];
            format!("empty query — supply OQL, e.g. `SELECT * FROM {example}`")
        } else {
            "empty query — supply OQL, e.g. `SELECT * FROM java.lang.String`".to_string()
        };
        return Err(vec![plain(msg)]);
    }

    let folded = fold_constant_scalar_subqueries(src);
    let rewritten = rewrite_string_dot_method(&folded);
    let src = rewritten.as_ref();
    // Tokenizer errors have no chumsky span to underline; surface the message.
    let toks = match tokenize_spanned(src) {
        Ok(t) => t,
        Err(e) => return Err(vec![plain(format!("tokenize error: {e}"))]),
    };
    // WITH (CTE) queries: structural WITH errors and CTE-body errors come
    // back as plain messages from parse_tokens — skip the caret renderer.
    if starts_with_with(&toks) {
        return parse_tokens(&toks, src, ctx).map_err(|m| vec![plain(m)]);
    }
    let eoi: SimpleSpan = (src.len()..src.len()).into();
    let stream = Stream::from_iter(toks).map(eoi, |(t, s): (Token, SimpleSpan)| (t, s));
    match parser().parse(stream).into_result() {
        Ok(mut q) => {
            promote_text_receivers(&mut q);
            if let Err(m) = hoist_alias_order_keys(&mut q) {
                return Err(vec![plain(m)]);
            }
            crate::query::plan::normalize_late_leaves(&mut q);
            Ok(q)
        }
        Err(errs) => {
            let mut diags: Vec<ParseDiagnostic> = Vec::new();
            for e in &errs {
                let span = *e.span();
                let detail = build_error_detail(src, e, ctx);

                let mut out = Vec::new();
                // Guard against inverted spans (start > end) which ariadne panics on.
                let label_range = span.start.min(span.end)
                    ..span.start.max(span.end).max(span.start + 1).min(src.len());

                let mut report = Report::build(ReportKind::Error, ("query", span.into_range()))
                    .with_message(&detail.message)
                    .with_label(
                        Label::new(("query", label_range))
                            .with_message(&detail.message)
                            .with_color(Color::Red),
                    );

                if let Some(n) = &detail.note {
                    report = report.with_note(n);
                }
                if let Some(h) = &detail.help {
                    report = report.with_help(h);
                }

                report
                    .finish()
                    .write(("query", Source::from(src)), &mut out)
                    .ok();
                let start = span.start.min(span.end).min(src.len());
                let before = &src.get(..start).unwrap_or(src);
                let line = before.matches('\n').count() + 1;
                let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
                diags.push(ParseDiagnostic {
                    message: detail.message.clone(),
                    note: detail.note.clone(),
                    help: detail.help.clone(),
                    span: Some((span.start.min(span.end), span.start.max(span.end))),
                    line: Some(line),
                    column: Some(column),
                    rendered: Some(String::from_utf8_lossy(&out).into_owned()),
                });
            }
            Err(diags)
        }
    }
}

/// Completion context extracted by parsing `src[..cursor_pos]` and inspecting
/// what the parser expected at the end.
pub struct CompletionContext {
    /// Labels from `.labelled("xyz")` parsers that were expected at the cursor.
    pub labels: Vec<String>,
    /// Specific `Token` variants that were expected at the cursor.
    pub tokens: Vec<Token>,
}

/// Parse `src[..cursor_pos]` and collect what the grammar expected next.
/// Returns an empty context on tokenisation failure.
pub fn parse_for_complete(src: &str, cursor_pos: usize) -> CompletionContext {
    let prefix = &src[..cursor_pos.min(src.len())];
    let toks = match tokenize_spanned(prefix) {
        Ok(t) => t,
        Err(_) => {
            return CompletionContext {
                labels: vec![],
                tokens: vec![],
            };
        }
    };
    let eoi_span: SimpleSpan = (cursor_pos..cursor_pos).into();
    let stream = Stream::from_iter(toks).map(eoi_span, |(t, s)| (t, s));
    let (_output, errors) = parser().parse(stream).into_output_errors();

    let mut labels: Vec<String> = Vec::new();
    let mut tokens: Vec<Token> = Vec::new();
    for err in &errors {
        // Only look at errors at or near the end of input
        if err.span().end + 1 < cursor_pos {
            continue;
        }
        for pat in err.expected() {
            match pat {
                chumsky::error::RichPattern::Label(s) => {
                    let s = s.to_string();
                    if !labels.contains(&s) {
                        labels.push(s);
                    }
                }
                chumsky::error::RichPattern::Token(t) if !tokens.contains(&**t) => {
                    tokens.push((**t).clone());
                }
                _ => {}
            }
        }
    }
    CompletionContext { labels, tokens }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::ast::*;

    // ---------- helpers ----------

    fn toks(src: &str) -> Vec<Token> {
        tokenize_spanned(src)
            .unwrap_or_else(|e| panic!("tokenize failed for {src:?}: {e}"))
            .into_iter()
            .map(|(t, _)| t)
            .collect()
    }
    fn id(s: &str) -> Token {
        Token::Ident(s.into())
    }
    // AST builders
    fn field(s: &str) -> Attr {
        Attr::Field(s.into())
    }
    // A field compared to a string literal is promoted by normalize_predicate
    // to RefPath{hops:[name], tail:ToString}. Use this helper in tests that
    // check the post-normalization AST of `field = "str"` / `field LIKE "str"`.
    fn field_str(s: &str) -> Attr {
        Attr::RefPath {
            hops: vec![s.to_string()],
            tail: Box::new(Attr::ToString(s.to_string())),
            role: crate::query::ast::RefRole::ProjectionOnly,
        }
    }
    fn cmp(lhs: Attr, op: CompareOp, rhs: Value) -> Predicate {
        Predicate::Compare {
            lhs: Expr::Attr(lhs),
            op,
            rhs: Expr::Lit(rhs),
        }
    }
    fn and(a: Predicate, b: Predicate) -> Predicate {
        Predicate::And(Box::new(a), Box::new(b))
    }
    fn or(a: Predicate, b: Predicate) -> Predicate {
        Predicate::Or(Box::new(a), Box::new(b))
    }
    fn not(a: Predicate) -> Predicate {
        Predicate::Not(Box::new(a))
    }
    fn q(
        distinct: bool,
        select: Vec<SelectItem>,
        instanceof: bool,
        class_name: &str,
        alias: Option<&str>,
        where_: Option<Predicate>,
        limit: Option<u64>,
    ) -> Query {
        let n = select.len();
        Query {
            ctes: vec![],
            distinct,
            select,
            select_aliases: vec![None; n],
            retained_set: false,
            from: FromSource::Class(ClassSpec {
                instanceof,
                class_name: class_name.into(),
                is_regex: false,
            }),
            alias: alias.map(|s| s.into()),
            joins: Vec::new(),
            where_,
            order_by: None,
            limit,
            offset: None,
            union_branches: Vec::new(),
            union_all: false,
            union_limit: None,
            union_order_by: None,
            from_refs: Vec::new(),
            group_by: Vec::new(),
            having: None,
            intersect_branches: Vec::new(),
            except_branches: Vec::new(),
        }
    }
    fn star() -> Vec<SelectItem> {
        vec![SelectItem::Star]
    }
    fn attr_sel(a: Attr) -> SelectItem {
        SelectItem::Attr(a)
    }
    fn agg(func: AggFunc, arg: SelectItem) -> SelectItem {
        SelectItem::Aggregate {
            func,
            arg: Box::new(arg),
            filter: None,
        }
    }

    #[test]
    fn parse_from_objects_numeric_id() {
        use super::FromSource;
        // Decimal → dense index (is_addr: false)
        assert_eq!(
            super::parse("SELECT * FROM OBJECTS 1").unwrap().from,
            FromSource::Object {
                id: 1,
                is_addr: false
            }
        );
        // Hex → heap address (is_addr: true)
        assert_eq!(
            super::parse("SELECT * FROM OBJECTS 0x10").unwrap().from,
            FromSource::Object {
                id: 16,
                is_addr: true
            }
        );
        assert_eq!(
            super::parse("SELECT * FROM OBJECTS 0x0").unwrap().from,
            FromSource::Object {
                id: 0,
                is_addr: true
            }
        );
    }
    #[test]
    fn reject_from_objects_expr_and_instanceof_addr() {
        let e = super::parse("SELECT * FROM OBJECTS (1 + 2)").unwrap_err();
        assert!(
            e.to_string().contains("arithmetic/boolean FROM-OBJECTS"),
            "got: {e}"
        );
        let e = super::parse("SELECT * FROM INSTANCEOF 0x1").unwrap_err();
        assert!(
            e.to_string().to_lowercase().contains("instanceof"),
            "got: {e}"
        );
    }

    // ============================================================
    // Group 1 — token-stream cases (input → expected Vec<Token>)
    // 15 cases exercising each token kind + lexer edge cases.
    // ============================================================

    #[test]
    fn token_stream_cases() {
        let cases: Vec<(&str, Vec<Token>)> = vec![
            // 1: keywords + star + dotted ident + alias
            (
                "SELECT * FROM java.lang.String s",
                vec![
                    id("SELECT"),
                    Token::Star,
                    id("FROM"),
                    id("java.lang.String"),
                    id("s"),
                ],
            ),
            // 2: @attr, comparison, int, AND, ident, eq, string
            (
                "WHERE @usedHeapSize > 100 AND name = \"foo\"",
                vec![
                    id("WHERE"),
                    Token::At("usedHeapSize".into()),
                    Token::Gt,
                    Token::Int(100),
                    id("AND"),
                    id("name"),
                    Token::Eq,
                    Token::Str("foo".into()),
                ],
            ),
            // 3: all comparison operators
            (
                "= != < <= > >=",
                vec![
                    Token::Eq,
                    Token::Ne,
                    Token::Lt,
                    Token::Le,
                    Token::Gt,
                    Token::Ge,
                ],
            ),
            // 4: parens + comma
            ("( , )", vec![Token::LParen, Token::Comma, Token::RParen]),
            // 5: negative float lexes as Minus + Float (unary minus is grammar-level)
            ("-3.5", vec![Token::Minus, Token::Float(3.5)]),
            // 6: negative int lexes as Minus + Int (unary minus is grammar-level)
            ("-42", vec![Token::Minus, Token::Int(42)]),
            // 7: float before int (no split of 1.5)
            ("1.5", vec![Token::Float(1.5)]),
            // 8: trailing-dot float (regex allows empty fraction)
            ("7.", vec![Token::Float(7.0)]),
            // 9: glob class name with '*'
            ("com.acme.*", vec![id("com.acme.*")]),
            // 10: embedded glob
            ("com.a*b.C", vec![id("com.a*b.C")]),
            // 11: inner-class '$'
            ("Outer$Inner", vec![id("Outer$Inner")]),
            // 12: underscore leading ident
            ("_hidden", vec![id("_hidden")]),
            // 13: empty string literal
            ("\"\"", vec![Token::Str("".into())]),
            // 14: string with spaces preserved
            ("\"a b c\"", vec![Token::Str("a b c".into())]),
            // 15: @attr with dot/dollar in name
            ("@a.b$c", vec![Token::At("a.b$c".into())]),
            // 16: bare star vs glob-ident disambiguation; dotted glob stays intact,
            //     but a bare `x*` (no dot) is now split into Ident + Star so that
            //     `n*2` parses as multiplication rather than a glob field.
            ("* x*", vec![Token::Star, id("x"), Token::Star]),
            // 17: whitespace (tabs/newlines) skipped
            (
                "SELECT\t*\nFROM\rC",
                vec![id("SELECT"), Token::Star, id("FROM"), id("C")],
            ),
            // 18: primitive array class name (trailing '[]')
            ("char[]", vec![id("char[]")]),
            // 19: object array class name (dotted + trailing '[]')
            ("java.lang.String[]", vec![id("java.lang.String[]")]),
            // 20: multi-dimensional array class name (repeated '[]')
            ("int[][]", vec![id("int[][]")]),
        ];
        for (src, expected) in cases {
            assert_eq!(toks(src), expected, "token stream mismatch for {src:?}");
        }
    }

    // ============================================================
    // Group 1b — arithmetic operator lexing
    // ============================================================

    #[test]
    fn lexes_arithmetic_operators() {
        let toks: Vec<Token> = crate::query::parse::tokenize_spanned("@a + 2 - 3 * 4 / 5")
            .unwrap()
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        assert_eq!(
            toks,
            vec![
                Token::At("a".into()),
                Token::Plus,
                Token::Int(2),
                Token::Minus,
                Token::Int(3),
                Token::Star,
                Token::Int(4),
                Token::Divide,
                Token::Int(5),
            ]
        );
    }

    #[test]
    fn minus_before_number_is_operator_not_negative_literal() {
        let toks: Vec<Token> = crate::query::parse::tokenize_spanned("1-2")
            .unwrap()
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        assert_eq!(toks, vec![Token::Int(1), Token::Minus, Token::Int(2)]);
    }

    // ============================================================
    // Group 2 — full-AST cases (input → expected Query)
    // 22 cases covering select/from/alias/where/limit combinations.
    // ============================================================

    #[test]
    fn ast_cases() {
        let cases: Vec<(&str, Query)> = vec![
            // 1: bare star + alias
            (
                "SELECT * FROM java.lang.String s",
                q(
                    false,
                    star(),
                    false,
                    "java.lang.String",
                    Some("s"),
                    None,
                    None,
                ),
            ),
            // 2: star, no alias
            (
                "SELECT * FROM C",
                q(false, star(), false, "C", None, None, None),
            ),
            // 3: DISTINCT
            (
                "SELECT DISTINCT name FROM C",
                q(
                    false,
                    vec![attr_sel(field("name"))],
                    false,
                    "C",
                    None,
                    None,
                    None,
                )
                .tap_distinct(),
            ),
            // 4: INSTANCEOF in FROM
            (
                "SELECT * FROM INSTANCEOF java.util.List",
                q(false, star(), true, "java.util.List", None, None, None),
            ),
            // 5: LIMIT
            (
                "SELECT * FROM C LIMIT 5",
                q(false, star(), false, "C", None, None, Some(5)),
            ),
            // 6: LIMIT 0 (zero allowed)
            (
                "SELECT * FROM C LIMIT 0",
                q(false, star(), false, "C", None, None, Some(0)),
            ),
            // 7: multiple select items
            (
                "SELECT @objectId, name, @usedHeapSize FROM C",
                q(
                    false,
                    vec![
                        attr_sel(Attr::ObjectId),
                        attr_sel(field("name")),
                        attr_sel(Attr::UsedHeapSize),
                    ],
                    false,
                    "C",
                    None,
                    None,
                    None,
                ),
            ),
            // 8: all built-in attrs
            (
                "SELECT @objectId, @objectAddress, @usedHeapSize, @displayName, @length FROM C",
                q(
                    false,
                    vec![
                        attr_sel(Attr::ObjectId),
                        attr_sel(Attr::ObjectAddress),
                        attr_sel(Attr::UsedHeapSize),
                        attr_sel(Attr::DisplayName),
                        attr_sel(Attr::Length),
                    ],
                    false,
                    "C",
                    None,
                    None,
                    None,
                ),
            ),
            // 9: classof(alias)
            (
                "SELECT classof(s) FROM java.lang.String s",
                q(
                    false,
                    vec![attr_sel(Attr::ClassOf)],
                    false,
                    "java.lang.String",
                    Some("s"),
                    None,
                    None,
                ),
            ),
            // 10: COUNT(*)
            (
                "SELECT COUNT(*) FROM C",
                q(
                    false,
                    vec![agg(AggFunc::Count, SelectItem::Star)],
                    false,
                    "C",
                    None,
                    None,
                    None,
                ),
            ),
            // 11: SUM(@usedHeapSize)
            (
                "SELECT SUM(@usedHeapSize) FROM C",
                q(
                    false,
                    vec![agg(AggFunc::Sum, attr_sel(Attr::UsedHeapSize))],
                    false,
                    "C",
                    None,
                    None,
                    None,
                ),
            ),
            // 12: MIN/MAX/AVG mixed
            (
                "SELECT MIN(x), MAX(x), AVG(x) FROM C",
                q(
                    false,
                    vec![
                        agg(AggFunc::Min, attr_sel(field("x"))),
                        agg(AggFunc::Max, attr_sel(field("x"))),
                        agg(AggFunc::Avg, attr_sel(field("x"))),
                    ],
                    false,
                    "C",
                    None,
                    None,
                    None,
                ),
            ),
            // 13: simple WHERE compare int
            (
                "SELECT * FROM C WHERE hash > 0",
                q(
                    false,
                    star(),
                    false,
                    "C",
                    None,
                    Some(cmp(field("hash"), CompareOp::Gt, Value::Int(0))),
                    None,
                ),
            ),
            // 14: WHERE compare string
            (
                "SELECT * FROM C WHERE name = \"main\"",
                q(
                    false,
                    star(),
                    false,
                    "C",
                    None,
                    Some(cmp(
                        field_str("name"),
                        CompareOp::Eq,
                        Value::Str("main".into()),
                    )),
                    None,
                ),
            ),
            // 15: WHERE compare float
            (
                "SELECT * FROM C WHERE ratio <= 1.5",
                q(
                    false,
                    star(),
                    false,
                    "C",
                    None,
                    Some(cmp(field("ratio"), CompareOp::Le, Value::Float(1.5))),
                    None,
                ),
            ),
            // 16: WHERE bool true
            (
                "SELECT * FROM C WHERE flag = true",
                q(
                    false,
                    star(),
                    false,
                    "C",
                    None,
                    Some(cmp(field("flag"), CompareOp::Eq, Value::Bool(true))),
                    None,
                ),
            ),
            // 17: WHERE bool false + null (case-insensitive keywords)
            (
                "SELECT * FROM C WHERE a = FALSE AND b != NULL",
                q(
                    false,
                    star(),
                    false,
                    "C",
                    None,
                    Some(and(
                        cmp(field("a"), CompareOp::Eq, Value::Bool(false)),
                        cmp(field("b"), CompareOp::Ne, Value::Null),
                    )),
                    None,
                ),
            ),
            // 18: precedence NOT/AND/OR
            (
                "SELECT * FROM C WHERE NOT a = 1 OR b = 2 AND c = 3",
                q(
                    false,
                    star(),
                    false,
                    "C",
                    None,
                    Some(or(
                        not(cmp(field("a"), CompareOp::Eq, Value::Int(1))),
                        and(
                            cmp(field("b"), CompareOp::Eq, Value::Int(2)),
                            cmp(field("c"), CompareOp::Eq, Value::Int(3)),
                        ),
                    )),
                    None,
                ),
            ),
            // 19: parenthesized predicate overrides precedence
            (
                "SELECT * FROM C WHERE (a = 1 OR b = 2) AND c = 3",
                q(
                    false,
                    star(),
                    false,
                    "C",
                    None,
                    Some(and(
                        or(
                            cmp(field("a"), CompareOp::Eq, Value::Int(1)),
                            cmp(field("b"), CompareOp::Eq, Value::Int(2)),
                        ),
                        cmp(field("c"), CompareOp::Eq, Value::Int(3)),
                    )),
                    None,
                ),
            ),
            // 20: predicate-level INSTANCEOF
            (
                "SELECT * FROM C WHERE s INSTANCEOF java.lang.String",
                q(
                    false,
                    star(),
                    false,
                    "C",
                    None,
                    Some(Predicate::InstanceOf("java.lang.String".into())),
                    None,
                ),
            ),
            // 21: double negation
            (
                "SELECT * FROM C WHERE NOT NOT a = 1",
                q(
                    false,
                    star(),
                    false,
                    "C",
                    None,
                    Some(not(not(cmp(field("a"), CompareOp::Eq, Value::Int(1))))),
                    None,
                ),
            ),
            // 22: everything at once — DISTINCT + INSTANCEOF + alias + WHERE + LIMIT
            (
                "SELECT DISTINCT @objectId, name FROM INSTANCEOF java.lang.Thread t \
                 WHERE @usedHeapSize >= 100 AND name != \"main\" LIMIT 5",
                q(
                    true,
                    vec![attr_sel(Attr::ObjectId), attr_sel(field("name"))],
                    true,
                    "java.lang.Thread",
                    Some("t"),
                    Some(and(
                        cmp(Attr::UsedHeapSize, CompareOp::Ge, Value::Int(100)),
                        cmp(field_str("name"), CompareOp::Ne, Value::Str("main".into())),
                    )),
                    Some(5),
                ),
            ),
            // 23: negative int literal in WHERE
            (
                "SELECT * FROM C WHERE delta = -7",
                q(
                    false,
                    star(),
                    false,
                    "C",
                    None,
                    Some(cmp(field("delta"), CompareOp::Eq, Value::Int(-7))),
                    None,
                ),
            ),
            // 24: nested aggregate arg (AGG over attr)
            (
                "SELECT COUNT(name) FROM C",
                q(
                    false,
                    vec![agg(AggFunc::Count, attr_sel(field("name")))],
                    false,
                    "C",
                    None,
                    None,
                    None,
                ),
            ),
        ];
        for (src, expected) in cases {
            let got = parse(src).unwrap_or_else(|e| panic!("parse failed for {src:?}: {}", e.0));
            assert_eq!(got, expected, "AST mismatch for {src:?}");
        }
    }

    // ============================================================
    // Group 3 — error cases: compact single-line message w/ line:col
    // 12 cases of malformed input.
    // ============================================================

    #[test]
    fn error_cases() {
        // Each entry: (src, substring the message must contain)
        let cases: Vec<(&str, &str)> = vec![
            ("", "empty query"),                            // 1 empty
            ("SELECT", "unexpected"),                       // 2 select only
            ("SELECT *", "unexpected"),                     // 3 missing FROM
            ("SELECT * FROM", "unexpected"),                // 4 FROM no class
            ("SELECT * FROM C bogus extra", "unexpected"),  // 5 trailing garbage
            ("SELECT @bogus FROM C", "bogus"),              // 6 unknown builtin attr
            ("SELECT * FROM C WHERE hash >", "unexpected"), // 7 dangling operator
            ("SELECT * FROM C WHERE hash", "unexpected"),   // 8 missing operator+rhs
            ("SELECT * FROM C LIMIT abc", "unexpected"),    // 9 non-int limit
            ("SELECT * FROM C LIMIT -1", "unexpected"),     // 10 negative limit rejected
            ("SELECT COUNT * FROM C", "unexpected"),        // 11 agg missing paren
            ("SELECT * FROM C WHERE (a = 1", "unexpected"), // 12 unbalanced paren
            ("SELECT , FROM C", "unexpected"),              // 13 empty select item
            ("SELECT * FROM C WHERE a = ", "unexpected"),   // 14 missing rhs value
            ("SELECT * FROM C WHERE a == 1", "unexpected"), // 15 bad operator ==
        ];
        for (src, needle) in cases {
            let err = parse(src)
                .err()
                .unwrap_or_else(|| panic!("expected parse error for {src:?}"))
                .0;
            assert!(!err.is_empty(), "empty error for {src:?}");
            assert!(
                !err.contains('\n'),
                "expected single-line error for {src:?}, got: {err}"
            );
            assert!(
                err.contains(needle),
                "error for {src:?} should contain {needle:?}, got: {err}"
            );
            // Compact messages carry a line:col (except tokenizer-offset errors
            // and the blank-query guard, which fires before any tokens exist).
            if !src.trim().is_empty() {
                assert!(
                    err.contains(':') || err.contains("offset"),
                    "error for {src:?} should carry a location, got: {err}"
                );
            }
        }
    }

    #[test]
    fn tokenizer_error_cases() {
        // Bytes logos can't lex: report an offset. `#` and `&` are not in any regex.
        for src in ["SELECT * FROM C WHERE a = #", "a & b", "SELECT ~ FROM C"] {
            let err = tokenize_spanned(src)
                .err()
                .unwrap_or_else(|| panic!("expected tokenize error for {src:?}"));
            assert!(err.contains("offset"), "got: {err}");
        }
        // Unterminated string: the lone `"` cannot start a valid string token.
        let err = tokenize_spanned("name = \"foo").unwrap_err();
        assert!(err.contains("offset"), "got: {err}");
    }

    #[test]
    fn single_quoted_string_hints_double_quotes() {
        // SQL users reach for single quotes; OQL strings use double quotes.
        let err = tokenize_spanned("@displayName = 'foo'").unwrap_err();
        assert!(
            err.contains("double quotes") && err.contains("\"foo\""),
            "expected a double-quote hint for 'foo', got: {err}"
        );
        // The single-char case is still a valid char literal (no error).
        assert!(
            tokenize_spanned("x = 'a'").is_ok(),
            "'a' is a valid char literal"
        );
    }

    // ---------- targeted unit tests ----------

    #[test]
    fn union_two_branches_parses() {
        let q =
            parse("SELECT * FROM java.lang.String UNION SELECT * FROM java.lang.Integer").unwrap();
        assert_eq!(q.union_branches.len(), 1);
        assert_eq!(q.union_branches[0].from.class_name(), "java.lang.Integer");
        assert!(
            q.union_branches[0].union_branches.is_empty(),
            "branches must be flat, not nested"
        );
    }
    #[test]
    fn union_three_branches_flat() {
        let q = parse("SELECT * FROM A UNION SELECT * FROM B UNION SELECT * FROM C").unwrap();
        assert_eq!(q.union_branches.len(), 2);
        assert_eq!(q.union_branches[0].from.class_name(), "B");
        assert_eq!(q.union_branches[1].from.class_name(), "C");
        assert!(q.union_branches.iter().all(|b| b.union_branches.is_empty()));
    }
    #[test]
    fn no_union_leaves_branches_empty() {
        assert!(parse("SELECT * FROM C").unwrap().union_branches.is_empty());
    }

    // ---------- top-level union-wide LIMIT (MAT gap #6) ----------

    #[test]
    fn union_wide_limit_parenthesized_form() {
        // MAT applies a trailing LIMIT to the WHOLE union. With a parenthesized
        // last branch, the trailing `LIMIT 5` sits at the top level and must land
        // in `union_limit`, NOT on any branch.
        let q =
            parse("SELECT * FROM java.lang.String UNION (SELECT * FROM java.lang.Object) LIMIT 5")
                .unwrap();
        assert_eq!(q.union_branches.len(), 1, "head + 1 branch");
        assert_eq!(
            q.union_limit,
            Some(5),
            "trailing LIMIT after `)` must be union-wide"
        );
        // The per-branch limit must be untouched (the LIMIT is not inside the parens).
        assert_eq!(q.limit, None, "head branch keeps no per-branch LIMIT");
        assert_eq!(q.union_branches[0].limit, None, "branch keeps no LIMIT");
    }

    #[test]
    fn union_wide_limit_bare_form_binds_union_wide() {
        // DECISION (pinned): the bare form `... UNION SELECT ... LIMIT 5` binds the
        // trailing LIMIT UNION-WIDE (to match Eclipse MAT), NOT to the last branch.
        // A bare branch has no closing token, so the LIMIT is parsed at the top
        // level after the branch tail and stored in `union_limit`.
        let q = parse("SELECT * FROM A UNION SELECT * FROM B LIMIT 5").unwrap();
        assert_eq!(q.union_branches.len(), 1);
        assert_eq!(
            q.union_limit,
            Some(5),
            "bare-form trailing LIMIT is union-wide"
        );
        assert_eq!(q.limit, None, "head keeps no per-branch LIMIT");
        assert_eq!(
            q.union_branches[0].limit, None,
            "last branch must NOT absorb the union-wide LIMIT"
        );
    }

    #[test]
    fn union_wide_limit_absent_is_none() {
        // No trailing LIMIT → union_limit stays None (old behavior, OVERALL cap only).
        let q = parse("SELECT * FROM A UNION SELECT * FROM B").unwrap();
        assert_eq!(q.union_limit, None);
    }

    #[test]
    fn single_query_union_limit_is_none() {
        // A non-union query never sets union_limit, even with a per-branch LIMIT.
        let q = parse("SELECT * FROM C LIMIT 5").unwrap();
        assert_eq!(q.union_limit, None, "single query has no union_limit");
        assert_eq!(q.limit, Some(5), "single-query LIMIT stays per-query");
    }

    #[test]
    fn union_wide_limit_zero_parses() {
        let q = parse("SELECT * FROM A UNION SELECT * FROM B LIMIT 0").unwrap();
        assert_eq!(q.union_limit, Some(0));
    }

    // ---------- PERCENTILE / MEDIAN aggregates ----------

    #[test]
    fn median_parses_as_single_arg_aggregate() {
        let q = parse("SELECT MEDIAN(@usedHeapSize) FROM C").unwrap();
        assert_eq!(
            q.select,
            vec![agg(AggFunc::Median, attr_sel(Attr::UsedHeapSize))]
        );
    }

    #[test]
    fn percentile_parses_with_integer_arg() {
        let q = parse("SELECT PERCENTILE(@usedHeapSize, 95) FROM C").unwrap();
        assert_eq!(
            q.select,
            vec![agg(AggFunc::Percentile(95), attr_sel(Attr::UsedHeapSize))]
        );
    }

    #[test]
    fn percentile_boundary_values_parse() {
        assert_eq!(
            parse("SELECT PERCENTILE(@usedHeapSize, 1) FROM C")
                .unwrap()
                .select,
            vec![agg(AggFunc::Percentile(1), attr_sel(Attr::UsedHeapSize))]
        );
        assert_eq!(
            parse("SELECT PERCENTILE(@usedHeapSize, 100) FROM C")
                .unwrap()
                .select,
            vec![agg(AggFunc::Percentile(100), attr_sel(Attr::UsedHeapSize))]
        );
    }

    #[test]
    fn percentile_out_of_range_is_actionable_error() {
        for bad in ["0", "101", "200"] {
            let src = format!("SELECT PERCENTILE(@usedHeapSize, {bad}) FROM C");
            let err = parse(&src).unwrap_err().0;
            assert!(
                err.contains("between 1 and 100"),
                "p={bad} should give an actionable range error, got: {err}"
            );
        }
    }

    #[test]
    fn percentile_missing_second_arg_is_error() {
        // A lone-arg PERCENTILE is not a valid MEDIAN alias; the comma+int are
        // required and its absence must not silently fall through to a field.
        assert!(parse("SELECT PERCENTILE(@usedHeapSize) FROM C").is_err());
    }

    #[test]
    fn percentile_case_insensitive() {
        let q = parse("SELECT percentile(@usedHeapSize, 50) FROM C").unwrap();
        assert_eq!(
            q.select,
            vec![agg(AggFunc::Percentile(50), attr_sel(Attr::UsedHeapSize))]
        );
    }

    #[test]
    fn union_branch_inner_limit_preserved_with_union_wide_limit() {
        // A parenthesized branch may carry its OWN LIMIT (inside the parens) AND
        // the whole union may carry a trailing union-wide LIMIT after the `)`.
        let q = parse("SELECT * FROM A UNION (SELECT * FROM B LIMIT 3) LIMIT 5").unwrap();
        assert_eq!(q.union_branches.len(), 1);
        assert_eq!(
            q.union_branches[0].limit,
            Some(3),
            "the branch's own LIMIT (inside parens) is preserved"
        );
        assert_eq!(q.union_limit, Some(5), "trailing LIMIT is union-wide");
    }

    // ---------- parenthesized UNION branches (MAT canonical form) ----------

    #[test]
    fn union_parenthesized_branch_parses() {
        let q = parse("SELECT * FROM java.lang.String UNION (SELECT * FROM java.lang.Integer)")
            .unwrap();
        assert_eq!(q.union_branches.len(), 1);
        let branch = &q.union_branches[0];
        assert_eq!(branch.from.class_name(), "java.lang.Integer");
        assert_eq!(branch.select, vec![SelectItem::Star]);
        assert!(
            branch.union_branches.is_empty(),
            "branches must be flat, not nested"
        );
    }

    #[test]
    fn union_parenthesized_branch_equals_bare_branch() {
        // A parenthesized branch unwraps to the SAME branch AST as the bare form.
        let bare =
            parse("SELECT * FROM java.lang.String UNION SELECT * FROM java.lang.Integer").unwrap();
        let paren = parse("SELECT * FROM java.lang.String UNION (SELECT * FROM java.lang.Integer)")
            .unwrap();
        assert_eq!(bare.union_branches, paren.union_branches);
    }

    #[test]
    fn union_bare_branch_still_parses() {
        // Regression: the bare (unparenthesized) branch form still works.
        let q = parse("SELECT * FROM A UNION SELECT * FROM B").unwrap();
        assert_eq!(q.union_branches.len(), 1);
        assert_eq!(q.union_branches[0].from.class_name(), "B");
    }

    #[test]
    fn union_multiple_parenthesized_branches() {
        let q = parse("SELECT * FROM A UNION (SELECT * FROM B) UNION (SELECT * FROM C)").unwrap();
        assert_eq!(q.union_branches.len(), 2);
        assert_eq!(q.union_branches[0].from.class_name(), "B");
        assert_eq!(q.union_branches[1].from.class_name(), "C");
        assert!(q.union_branches.iter().all(|b| b.union_branches.is_empty()));
    }

    #[test]
    fn union_mixed_bare_and_parenthesized_branches() {
        let q = parse("SELECT * FROM A UNION (SELECT * FROM B) UNION SELECT * FROM C").unwrap();
        assert_eq!(q.union_branches.len(), 2);
        assert_eq!(q.union_branches[0].from.class_name(), "B");
        assert_eq!(q.union_branches[1].from.class_name(), "C");
    }

    #[test]
    fn union_parenthesized_branch_with_where_and_limit() {
        // The full base_query grammar is available inside the branch parens.
        let q =
            parse("SELECT * FROM A UNION (SELECT * FROM B b WHERE b.hash > 0 LIMIT 5)").unwrap();
        assert_eq!(q.union_branches.len(), 1);
        let branch = &q.union_branches[0];
        assert_eq!(branch.from.class_name(), "B");
        assert!(branch.where_.is_some(), "branch WHERE must be populated");
        assert_eq!(branch.limit, Some(5), "branch LIMIT must be populated");
    }

    #[test]
    fn union_unterminated_parenthesized_branch_errors() {
        // Missing `)` after a parenthesized branch is an actionable parse error.
        let err = parse("SELECT * FROM A UNION (SELECT * FROM B")
            .unwrap_err()
            .0;
        assert!(
            !err.is_empty(),
            "expected non-empty error for unterminated UNION branch"
        );
    }

    #[test]
    fn from_subquery_parses() {
        let q = parse("SELECT * FROM (SELECT * FROM java.lang.String) x").unwrap();
        match &q.from {
            FromSource::Subquery(inner) => {
                assert_eq!(inner.from.class_name(), "java.lang.String");
                assert!(inner.union_branches.is_empty());
            }
            other => panic!("expected subquery FROM, got {other:?}"),
        }
        assert_eq!(q.alias.as_deref(), Some("x"));
    }

    #[test]
    fn from_class_still_parses_after_migration() {
        let q = parse("SELECT * FROM java.lang.String s").unwrap();
        assert_eq!(q.from.class_name(), "java.lang.String");
        assert!(!q.from.instanceof());
        assert!(q.from.as_subquery().is_none());
        assert_eq!(q.alias.as_deref(), Some("s"));
    }

    #[test]
    fn from_instanceof_class_sets_flag() {
        let q = parse("SELECT * FROM INSTANCEOF java.util.List").unwrap();
        assert!(
            q.from.instanceof(),
            "INSTANCEOF flag must survive migration"
        );
        assert_eq!(q.from.class_name(), "java.util.List");
    }

    // ---------- MAT gap #5: quoted/regex FROM class pattern ----------

    #[test]
    fn from_quoted_string_is_regex() {
        let q = parse(r#"SELECT * FROM "java.lang.*""#).unwrap();
        let spec = q.from.class_spec().expect("class source");
        assert_eq!(
            spec,
            &ClassSpec {
                instanceof: false,
                class_name: "java.lang.*".into(),
                is_regex: true,
            }
        );
    }

    #[test]
    fn from_quoted_alternation_regex() {
        let q = parse(r#"SELECT * FROM ".*Ab.*|java.lang.Runtime""#).unwrap();
        let spec = q.from.class_spec().expect("class source");
        assert!(spec.is_regex, "double-quoted FROM must set is_regex");
        assert_eq!(spec.class_name, ".*Ab.*|java.lang.Runtime");
    }

    #[test]
    fn from_bare_ident_is_not_regex() {
        let q = parse("SELECT * FROM java.lang.String").unwrap();
        let spec = q.from.class_spec().expect("class source");
        assert!(!spec.is_regex, "bare-ident FROM must NOT be regex");
    }

    #[test]
    fn from_bare_glob_is_not_regex() {
        let q = parse("SELECT * FROM com.acme.*").unwrap();
        let spec = q.from.class_spec().expect("class source");
        assert!(!spec.is_regex, "bare-glob FROM must NOT be regex");
        assert_eq!(spec.class_name, "com.acme.*");
    }

    #[test]
    fn from_quoted_array_type_parses() {
        // "byte[]" is a valid Java type name but an invalid regex (unclosed char class).
        // The parser must accept it and compile_from_regex must fall back to literal match.
        let q = parse(r#"SELECT * FROM "byte[]""#).unwrap();
        let spec = q.from.class_spec().expect("class source");
        assert!(spec.is_regex, "quoted FROM sets is_regex");
        assert_eq!(spec.class_name, "byte[]");
        // compile_from_regex must succeed (fallback to escaped literal).
        assert!(
            crate::query::execute::compile_from_regex(spec).is_ok(),
            "compile_from_regex must not fail for 'byte[]'"
        );
    }

    #[test]
    fn nested_case_when_parses() {
        // CASE WHEN ... THEN CASE WHEN ... ELSE ... END ELSE ... END
        let q = parse(
            r#"SELECT CASE WHEN x > 4 THEN "hi" ELSE CASE WHEN x > 2 THEN "mid" ELSE "lo" END END FROM java.lang.Object"#,
        );
        assert!(q.is_ok(), "nested CASE WHEN must parse: {:?}", q.err());
    }

    #[test]
    fn instanceof_with_quoted_regex_is_rejected() {
        let err = parse(r#"SELECT * FROM INSTANCEOF "java.lang.*""#)
            .expect_err("INSTANCEOF with a quoted regex must be rejected");
        assert!(
            err.0.contains("INSTANCEOF") && err.0.to_lowercase().contains("bare class name"),
            "error must actionably explain INSTANCEOF needs a bare class name; got: {}",
            err.0
        );
    }

    #[test]
    fn instanceof_with_bare_ident_still_valid() {
        let q = parse("SELECT * FROM INSTANCEOF java.util.List").unwrap();
        let spec = q.from.class_spec().expect("class source");
        assert!(spec.instanceof);
        assert!(!spec.is_regex);
    }

    #[test]
    fn from_quoted_regex_with_alias() {
        let q = parse(r#"SELECT * FROM "java\.lang\..*" s"#).unwrap();
        let spec = q.from.class_spec().expect("class source");
        assert!(spec.is_regex);
        assert_eq!(spec.class_name, r"java\.lang\..*");
        assert_eq!(q.alias.as_deref(), Some("s"));
    }

    #[test]
    fn refpath_two_hops_parses() {
        let q = parse("SELECT x.parent.name FROM Node x").unwrap();
        match &q.select[0] {
            SelectItem::Attr(Attr::RefPath { hops, tail, .. }) => {
                assert_eq!(hops, &vec!["parent".to_string()]);
                assert!(matches!(**tail, Attr::Field(ref f) if f == "name"));
            }
            other => panic!("expected RefPath, got {other:?}"),
        }
    }

    #[test]
    fn refpath_bare_single_segment_stays_field() {
        // `x.name` — one segment after alias-strip — is a plain field, not a RefPath.
        let q = parse("SELECT x.name FROM Node x").unwrap();
        match &q.select[0] {
            SelectItem::Attr(Attr::Field(f)) => assert_eq!(f, "name"),
            other => panic!("expected bare Field, got {other:?}"),
        }
    }

    #[test]
    fn refpath_without_alias_keeps_leading_segment() {
        // No alias bound: `a.b.c` has three segments, all real hops+tail.
        let q = parse("SELECT a.b.c FROM Node").unwrap();
        match &q.select[0] {
            SelectItem::Attr(Attr::RefPath { hops, tail, .. }) => {
                assert_eq!(hops, &vec!["a".to_string(), "b".to_string()]);
                assert!(matches!(**tail, Attr::Field(ref f) if f == "c"));
            }
            other => panic!("expected RefPath, got {other:?}"),
        }
    }

    #[test]
    fn refpath_in_where_parses() {
        let q = parse("SELECT * FROM Node x WHERE x.parent.id = 7").unwrap();
        match q.where_.as_ref().unwrap() {
            Predicate::Compare {
                lhs: Expr::Attr(Attr::RefPath { hops, tail, .. }),
                ..
            } => {
                assert_eq!(hops, &vec!["parent".to_string()]);
                assert!(matches!(**tail, Attr::Field(ref f) if f == "id"));
            }
            other => panic!("expected RefPath compare, got {other:?}"),
        }
    }

    #[test]
    fn union_inside_subquery_is_rejected() {
        // UNION is unreachable inside the parenthesized base_query, so the inner
        // UNION fails to parse (located error) rather than silently nesting.
        let err = parse("SELECT * FROM (SELECT * FROM A UNION SELECT * FROM B) x")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("unexpected"),
            "expected a located parse error, got: {err}"
        );
        assert!(
            err.contains(':'),
            "error should carry a line:col location, got: {err}"
        );
    }

    #[test]
    fn in_subquery_parses() {
        let q = parse("SELECT * FROM java.lang.String s WHERE @objectAddress IN (SELECT * FROM java.lang.Integer)").unwrap();
        match q.where_.as_ref().unwrap() {
            Predicate::InSubquery { lhs, inner } => {
                assert!(matches!(lhs, Attr::ObjectAddress));
                assert_eq!(inner.from.class_name(), "java.lang.Integer");
                assert!(inner.union_branches.is_empty());
            }
            other => panic!("expected InSubquery, got {other:?}"),
        }
    }

    #[test]
    fn in_subquery_combines_with_and() {
        // `IN (...)` composes as a normal primary inside a boolean predicate.
        let q = parse(
            "SELECT * FROM java.lang.String s WHERE hash > 0 AND @objectAddress IN (SELECT * FROM C)",
        )
        .unwrap();
        match q.where_.as_ref().unwrap() {
            Predicate::And(l, r) => {
                assert!(matches!(**l, Predicate::Compare { .. }));
                assert!(matches!(**r, Predicate::InSubquery { .. }));
            }
            other => panic!("expected AND(compare, InSubquery), got {other:?}"),
        }
    }

    #[test]
    fn in_subquery_on_object_id_parses() {
        let q =
            parse("SELECT * FROM C WHERE @objectId IN (SELECT @objectId FROM java.lang.Integer)")
                .unwrap();
        match q.where_.as_ref().unwrap() {
            Predicate::InSubquery { lhs, inner } => {
                assert!(matches!(lhs, Attr::ObjectId));
                assert_eq!(inner.from.class_name(), "java.lang.Integer");
            }
            other => panic!("expected InSubquery, got {other:?}"),
        }
    }

    #[test]
    fn union_inside_in_subquery_is_rejected() {
        // UNION is unreachable inside the parenthesized base_query, so a UNION
        // within an IN-subquery is a located parse error, not a silent nesting.
        let err = parse(
            "SELECT * FROM C WHERE @objectAddress IN (SELECT * FROM A UNION SELECT * FROM B)",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("unexpected"),
            "expected a located parse error, got: {err}"
        );
        assert!(
            err.contains(':'),
            "error should carry a line:col location, got: {err}"
        );
    }

    #[test]
    fn parse_dominators_attr() {
        let q = parse("SELECT dominators(s) FROM java.lang.String s").unwrap();
        assert_eq!(q.select.len(), 1);
        match &q.select[0] {
            SelectItem::Attr(Attr::Dominators(v)) => assert_eq!(v, "s"),
            other => panic!("expected Attr::Dominators, got {other:?}"),
        }
    }
    #[test]
    fn parse_dominatorof_attr() {
        let q = parse("SELECT dominatorof(s) FROM java.lang.String s").unwrap();
        match &q.select[0] {
            SelectItem::Attr(Attr::DominatorOf(v)) => assert_eq!(v, "s"),
            other => panic!("expected Attr::DominatorOf, got {other:?}"),
        }
    }
    #[test]
    fn parse_dominators_requires_arg() {
        let err = parse("SELECT dominators() FROM java.lang.String s").unwrap_err();
        assert!(
            err.to_string().contains("dominators(x) requires"),
            "unexpected error: {err}"
        );
    }
    #[test]
    fn parse_dominatorof_requires_arg() {
        let err = parse("SELECT dominatorof() FROM java.lang.String s").unwrap_err();
        assert!(
            err.to_string().contains("dominatorof(x) requires"),
            "unexpected error: {err}"
        );
    }
    #[test]
    fn parse_path_to_root() {
        let q = parse("SELECT pathToRoot(s) FROM java.lang.String s").unwrap();
        assert!(matches!(&q.select[0], SelectItem::Attr(Attr::PathToRoot(v)) if v == "s"));
    }
    #[test]
    fn parse_path_to_root_requires_arg() {
        let err = parse("SELECT pathToRoot() FROM java.lang.String s").unwrap_err();
        assert!(
            err.to_string().contains("pathToRoot(x) requires"),
            "unexpected error: {err}"
        );
    }
    #[test]
    fn parse_dominator_class_attr() {
        let q = parse("SELECT @dominatorClass FROM java.lang.String").unwrap();
        assert!(
            matches!(&q.select[0], SelectItem::Attr(Attr::DominatorClass)),
            "expected Attr::DominatorClass, got {:?}",
            q.select[0]
        );
    }
    #[test]
    fn parse_dominator_depth_attr() {
        let q = parse("SELECT @dominatorDepth FROM java.lang.String").unwrap();
        assert!(
            matches!(&q.select[0], SelectItem::Attr(Attr::DominatorDepth)),
            "expected Attr::DominatorDepth, got {:?}",
            q.select[0]
        );
    }
    #[test]
    fn dominators_in_select_list_with_other_items() {
        // A dominator attr coexists with a plain attr in the projection list.
        let q = parse("SELECT @objectId, dominators(s) FROM java.lang.String s").unwrap();
        assert_eq!(q.select.len(), 2);
        assert!(matches!(&q.select[1], SelectItem::Attr(Attr::Dominators(v)) if v == "s"));
    }
    #[test]
    fn dominatorof_report_error_names_function() {
        // The caret-rendered report also carries the actionable custom message.
        let rep = parse_or_report("SELECT dominatorof() FROM C").unwrap_err();
        assert!(
            rep.contains("dominatorof(x) requires"),
            "report missing message: {rep}"
        );
    }

    // ---------- @inbounds / @outbounds + path(a, b) ----------

    #[test]
    fn parse_inbounds_attr() {
        let q = parse("SELECT @inbounds FROM C").unwrap();
        assert_eq!(q.select, vec![attr_sel(Attr::Inbounds)]);
    }
    #[test]
    fn parse_outbounds_attr() {
        let q = parse("SELECT @outbounds FROM C").unwrap();
        assert_eq!(q.select, vec![attr_sel(Attr::Outbounds)]);
    }
    #[test]
    fn inbounds_usable_in_where() {
        // Goes through the same `attr` parser, so it is a valid compare LHS.
        let q = parse("SELECT @objectId FROM C WHERE @inbounds > 0").unwrap();
        match q.where_.as_ref().unwrap() {
            Predicate::Compare { lhs, .. } => {
                assert_eq!(lhs.as_attr().expect("Expr::Attr"), &Attr::Inbounds)
            }
            other => panic!("expected compare on @inbounds, got {other:?}"),
        }
    }
    #[test]
    fn outbounds_usable_in_where() {
        let q = parse("SELECT @objectId FROM C WHERE @outbounds != 0").unwrap();
        match q.where_.as_ref().unwrap() {
            Predicate::Compare { lhs, .. } => {
                assert_eq!(lhs.as_attr().expect("Expr::Attr"), &Attr::Outbounds)
            }
            other => panic!("expected compare on @outbounds, got {other:?}"),
        }
    }

    #[test]
    fn parse_path_alias_and_class() {
        // `path(s, java.lang.Thread)`: bare `s` → Alias, dotted → Class.
        let q = parse("SELECT path(s, java.lang.Thread) FROM C s").unwrap();
        assert_eq!(
            q.select,
            vec![SelectItem::Path {
                from: PathOperand::Alias("s".into()),
                to: PathOperand::Class("java.lang.Thread".into()),
            }]
        );
    }
    #[test]
    fn parse_path_both_aliases() {
        // Two bare idents (no `.`, no `*`) → both Alias.
        let q = parse("SELECT path(a, b) FROM C").unwrap();
        assert_eq!(
            q.select,
            vec![SelectItem::Path {
                from: PathOperand::Alias("a".into()),
                to: PathOperand::Alias("b".into()),
            }]
        );
    }
    #[test]
    fn parse_path_both_classes() {
        let q = parse("SELECT path(java.lang.String, java.lang.Integer) FROM C").unwrap();
        assert_eq!(
            q.select,
            vec![SelectItem::Path {
                from: PathOperand::Class("java.lang.String".into()),
                to: PathOperand::Class("java.lang.Integer".into()),
            }]
        );
    }
    #[test]
    fn parse_path_globbed_operand_is_class() {
        // A glob (`*`) marks a class pattern even without a `.`.
        let q = parse("SELECT path(s, com.acme.*) FROM C s").unwrap();
        assert_eq!(
            q.select,
            vec![SelectItem::Path {
                from: PathOperand::Alias("s".into()),
                to: PathOperand::Class("com.acme.*".into()),
            }]
        );
    }
    #[test]
    fn path_bare_field_without_parens_stays_field() {
        // `path` NOT followed by `(` is an ordinary field name (contextual ident).
        let q = parse("SELECT path FROM C").unwrap();
        assert_eq!(q.select, vec![attr_sel(field("path"))]);
    }
    #[test]
    fn path_dotted_field_without_parens_stays_field() {
        // `x.path` after alias-strip is a single-segment Field named `path`.
        let q = parse("SELECT x.path FROM C x").unwrap();
        assert_eq!(q.select, vec![attr_sel(field("path"))]);
    }
    #[test]
    fn path_coexists_with_other_select_items() {
        let q = parse("SELECT @objectId, path(s, C) FROM C s").unwrap();
        assert_eq!(
            q.select,
            vec![
                attr_sel(Attr::ObjectId),
                SelectItem::Path {
                    from: PathOperand::Alias("s".into()),
                    to: PathOperand::Alias("C".into()),
                },
            ]
        );
    }
    #[test]
    fn path_one_operand_is_error() {
        // `path(s)` — a single operand — must be a parse error, not silently accepted.
        let err = parse("SELECT path(s) FROM C s").unwrap_err().0;
        assert!(!err.is_empty(), "expected non-empty error for path(s)");
        assert!(
            !err.contains('\n'),
            "expected single-line error, got: {err}"
        );
    }
    #[test]
    fn inbounds_outbounds_in_attributes_const() {
        assert!(
            ATTRIBUTES.contains(&"@inbounds"),
            "ATTRIBUTES must include @inbounds"
        );
        assert!(
            ATTRIBUTES.contains(&"@outbounds"),
            "ATTRIBUTES must include @outbounds"
        );
    }

    #[test]
    fn parse_as_retained_set() {
        let q = parse("SELECT s AS RETAINED SET FROM java.lang.String s").unwrap();
        assert!(q.retained_set);
        assert_eq!(q.select.len(), 1);
    }
    #[test]
    fn parse_no_retained_set_default_false() {
        assert!(
            !parse("SELECT s FROM java.lang.String s")
                .unwrap()
                .retained_set
        );
    }
    #[test]
    fn parse_as_retained_plain_alias_ok() {
        // `AS retained` (no trailing SET) is now a valid column alias.
        let q = parse("SELECT s AS RETAINED FROM java.lang.String s").unwrap();
        assert!(
            !q.retained_set,
            "retained_set must be false for a plain alias"
        );
        assert_eq!(q.select_aliases[0].as_deref(), Some("RETAINED"));
    }
    #[test]
    fn parse_as_retained_set_still_reserved() {
        // `AS RETAINED SET` must still be parsed as the retained-set modifier,
        // not as alias + stray SET keyword.
        let q = parse("SELECT s AS RETAINED SET FROM java.lang.String s").unwrap();
        assert!(
            q.retained_set,
            "retained_set must be true for AS RETAINED SET"
        );
        // The alias should NOT be "RETAINED" — it was consumed by the modifier.
        assert!(
            q.select_aliases[0].as_deref() != Some("RETAINED"),
            "alias must not be RETAINED when AS RETAINED SET is used"
        );
    }
    #[test]
    fn parse_as_retained_aggregate_alias_ok() {
        // COUNT(*) AS retained is now valid — the common benchmark pattern.
        let q = parse("SELECT COUNT(*) AS retained FROM java.lang.String").unwrap();
        assert!(!q.retained_set);
        assert_eq!(q.select_aliases[0].as_deref(), Some("retained"));
    }
    #[test]
    fn parse_as_retained_set_with_where_and_limit() {
        // The modifier composes with the rest of the clause chain.
        let q = parse(
            "SELECT s AS RETAINED SET FROM java.lang.String s WHERE @retainedHeapSize > 0 LIMIT 5",
        )
        .unwrap();
        assert!(q.retained_set);
        assert!(q.where_.is_some());
        assert_eq!(q.limit, Some(5));
    }
    #[test]
    fn parse_as_retained_case_insensitive() {
        assert!(
            parse("SELECT s as retained set FROM C s")
                .unwrap()
                .retained_set
        );
    }

    #[test]
    fn parses_retained_heap_size_attr() {
        let q = parse("SELECT @retainedHeapSize FROM C").unwrap();
        assert_eq!(q.select, vec![SelectItem::Attr(Attr::RetainedHeapSize)]);
    }
    #[allow(dead_code)]
    fn retained_heap_alias_normalizes_to_retained_heap_size() {
        let q = parse("SELECT @retainedHeap FROM C").unwrap();
        assert_eq!(q.select, vec![SelectItem::Attr(Attr::RetainedHeapSize)]);
    }
    #[test]
    fn retained_heap_size_usable_in_where() {
        let q = parse("SELECT @objectId FROM C WHERE @retainedHeapSize > 1024").unwrap();
        assert!(q.where_.is_some());
    }

    #[test]
    fn parses_order_by_desc() {
        let q = parse("SELECT @objectId FROM C ORDER BY @retainedHeapSize DESC").unwrap();
        let ob = q.order_by.expect("ORDER BY parsed");
        assert_eq!(ob.keys.len(), 1);
        assert_eq!(ob.keys[0].0, Expr::Attr(Attr::RetainedHeapSize));
        assert_eq!(ob.keys[0].1, SortDir::Desc);
    }
    #[test]
    fn order_by_defaults_to_asc() {
        let q = parse("SELECT @objectId FROM C ORDER BY @usedHeapSize").unwrap();
        assert_eq!(q.order_by.unwrap().keys[0].1, SortDir::Asc);
    }
    #[test]
    fn order_by_before_limit() {
        let q = parse("SELECT @objectId FROM C ORDER BY @retainedHeapSize DESC LIMIT 10").unwrap();
        assert!(q.order_by.is_some());
        assert_eq!(q.limit, Some(10));
        assert_eq!(q.offset, None);
    }

    #[test]
    fn limit_with_offset() {
        let q = parse("SELECT @objectId FROM C LIMIT 5 OFFSET 10").unwrap();
        assert_eq!(q.limit, Some(5));
        assert_eq!(q.offset, Some(10));
    }

    #[test]
    fn offset_zero_is_accepted() {
        let q = parse("SELECT @objectId FROM C LIMIT 5 OFFSET 0").unwrap();
        assert_eq!(q.limit, Some(5));
        assert_eq!(q.offset, Some(0));
    }

    #[test]
    fn limit_without_offset_has_none_offset() {
        let q = parse("SELECT @objectId FROM C LIMIT 5").unwrap();
        assert_eq!(q.limit, Some(5));
        assert_eq!(q.offset, None);
    }
    #[test]
    fn no_order_by_is_none() {
        let q = parse("SELECT @objectId FROM C").unwrap();
        assert!(q.order_by.is_none());
    }

    #[test]
    fn span_tracks_byte_offsets() {
        let lg = tokenize_spanned("@usedHeapSize").expect("logos tokenizes");
        assert_eq!(lg.len(), 1);
        let (tok, span) = &lg[0];
        assert_eq!(*tok, Token::At("usedHeapSize".into()));
        assert_eq!((span.start, span.end), (0, 13));
    }

    #[test]
    fn line_col_basic() {
        assert_eq!(line_col("abc", 0), (1, 1));
        assert_eq!(line_col("abc", 2), (1, 3));
        assert_eq!(line_col("ab\ncd", 3), (2, 1));
        assert_eq!(line_col("ab\ncd", 4), (2, 2));
        assert_eq!(line_col("abc", 99), (1, 4)); // clamps past end
    }

    #[test]
    fn report_contains_caret_marker() {
        let rep = parse_or_report("SELCT * FROM C").unwrap_err();
        assert!(
            rep.contains("query:1:"),
            "expected caret location, got:\n{rep}"
        );
    }

    #[test]
    fn report_suggests_nearest_keyword_on_typo() {
        // The CLI/REPL caret diagnostic must carry the did-you-mean hint too,
        // not just the plain `parse` message the server uses.
        let rep = parse_or_report("SELCT * FROM C").unwrap_err();
        assert!(
            rep.contains("did you mean `SELECT`?"),
            "expected a SELECT suggestion in the report, got:\n{rep}"
        );
    }

    #[test]
    fn report_ok_on_valid_query() {
        assert!(parse_or_report("SELECT * FROM C").is_ok());
    }

    #[test]
    fn report_order_by_aggregate_hint_in_caret_diagnostic() {
        // ORDER BY COUNT(*) is now caught at plan time (parse succeeds; planner rejects it).
        let q = parse_or_report(
            "SELECT classof(x) AS class, COUNT(*) AS n \
             FROM INSTANCEOF java.lang.Object x \
             GROUP BY classof(x) \
             ORDER BY COUNT(*) DESC",
        )
        .unwrap();
        let err =
            crate::query::plan::plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap_err();
        assert!(
            err.0
                .contains("aggregate functions are not valid ORDER BY keys"),
            "expected aggregate hint in plan error, got:\n{}",
            err.0
        );
    }

    #[test]
    fn report_tokenizer_error_surfaced() {
        let rep = parse_or_report("SELECT * FROM C WHERE a = #").unwrap_err();
        assert!(rep.contains("tokenize error"), "got: {rep}");
    }

    // The canonical keyword slices must stay in sync with the parser's actual
    // matching logic — otherwise the REPL completer (which sources them via
    // `completion_words`) would drift from what the grammar accepts.

    #[test]
    fn agg_funcs_const_matches_parser() {
        for &f in AGG_FUNCS {
            // PERCENTILE is a two-arg aggregate with its own parser production
            // (not routed through `agg_func`), so it is validated separately.
            if f.eq_ignore_ascii_case("PERCENTILE") {
                assert!(
                    agg_func(f).is_none(),
                    "PERCENTILE should not be a single-arg agg_func"
                );
                assert!(
                    parse(&format!("SELECT {f}(@usedHeapSize, 50) FROM C")).is_ok(),
                    "parser rejects two-arg aggregate {f:?}"
                );
                continue;
            }
            assert!(
                agg_func(f).is_some(),
                "agg_func rejects declared AGG_FUNC {f:?}"
            );
            // ...and the query actually parses as an aggregate.
            assert!(
                parse(&format!("SELECT {f}(*) FROM C")).is_ok(),
                "parser rejects aggregate {f:?}"
            );
        }
    }

    #[test]
    fn reserved_const_matches_parser() {
        for &r in RESERVED {
            assert!(
                is_reserved(r),
                "is_reserved rejects declared RESERVED {r:?}"
            );
        }
    }

    #[test]
    fn attributes_const_all_parse() {
        for &a in ATTRIBUTES {
            // Each declared @attribute must parse as a SELECT column.
            assert!(
                parse(&format!("SELECT {a} FROM C")).is_ok(),
                "parser rejects declared attribute {a:?}"
            );
        }
    }

    #[test]
    fn completion_words_covers_all_sources() {
        let words = completion_words();
        for set in [KEYWORDS, RESERVED, AGG_FUNCS, ATTRIBUTES, FUNCS] {
            for &w in set {
                assert!(words.contains(&w), "completion_words missing {w:?}");
            }
        }
        let unique: std::collections::HashSet<_> = words.iter().collect();
        assert_eq!(words.len(), unique.len(), "completion_words has duplicates");
    }

    // ============================================================
    // Group — alias-qualified @attr (MAT: `s.@objectId`)
    // ============================================================

    #[test]
    fn parse_prefixed_at_attr_single_select() {
        let q = parse("SELECT s.@objectId FROM java.lang.String s").expect("should parse");
        assert_eq!(q.select, vec![attr_sel(Attr::ObjectId)]);
    }

    #[test]
    fn parse_multi_dot_prefixed_at_attr_builds_refpath() {
        // `a.b.@objectId` lexes as `Ident("a.b.")` + `At`; the leading alias `a`
        // is stripped and the remaining `b` becomes a reference hop, with the
        // `@objectId` as the RefPath tail (previously the whole prefix was
        // dropped, silently discarding the `b` hop).
        let q = parse("SELECT a.b.@objectId FROM java.lang.Object a").expect("should parse");
        assert_eq!(
            q.select,
            vec![attr_sel(Attr::RefPath {
                hops: vec!["b".to_string()],
                tail: Box::new(Attr::ObjectId),
                role: RefRole::ProjectionOnly,
            })],
        );
    }

    #[test]
    fn parse_prefixed_at_attr_with_dotted_field() {
        let q = parse("SELECT s.@objectId, s.hash FROM java.lang.String s").expect("should parse");
        assert_eq!(
            q.select,
            vec![attr_sel(Attr::ObjectId), attr_sel(field("hash"))],
            "prefix dropped from @attr; `s.hash` alias-stripped to Field(\"hash\")"
        );
    }

    #[test]
    fn parse_value_length_builds_refpath_with_length_tail() {
        // `s.value.@length` must resolve the `value` ref hop and project the
        // walked-to array's @length (an identity attr tail on a RefPath). The
        // leading alias `s` is stripped; `value` remains as the single hop.
        let q = parse("SELECT s.value.@length FROM java.lang.String s").expect("should parse");
        assert_eq!(
            q.select,
            vec![attr_sel(Attr::RefPath {
                hops: vec!["value".to_string()],
                tail: Box::new(Attr::Length),
                role: RefRole::ProjectionOnly,
            })],
        );
    }

    #[test]
    fn parse_at_attr_tail_in_where_builds_refpath() {
        // A `@length` tail on a RefPath is also valid inside WHERE.
        let q = parse("SELECT s FROM java.lang.String s WHERE s.value.@length > 3")
            .expect("should parse");
        match q.where_.as_ref().expect("where") {
            Predicate::Compare {
                lhs: Expr::Attr(Attr::RefPath { hops, tail, .. }),
                ..
            } => {
                assert_eq!(hops, &vec!["value".to_string()]);
                assert!(matches!(**tail, Attr::Length));
            }
            other => panic!("expected RefPath compare, got {other:?}"),
        }
    }

    #[test]
    fn parse_bare_at_attr_still_works() {
        let q = parse("SELECT @objectId FROM java.lang.String").expect("should parse");
        assert_eq!(q.select, vec![attr_sel(Attr::ObjectId)]);
    }

    #[test]
    fn parse_prefixed_at_attr_mixed_columns() {
        let q = parse(
            "SELECT s.@objectAddress, s.@usedHeapSize, s.@retainedHeapSize FROM java.lang.Object s",
        )
        .expect("should parse");
        assert_eq!(
            q.select,
            vec![
                attr_sel(Attr::ObjectAddress),
                attr_sel(Attr::UsedHeapSize),
                attr_sel(Attr::RetainedHeapSize),
            ]
        );
    }

    #[test]
    fn parse_prefixed_at_attr_unknown_name_errors() {
        let err = parse("SELECT s.@bogus FROM X s").expect_err("unknown @attr should error");
        assert!(
            err.0.contains("unknown @attribute"),
            "actionable error expected, got: {}",
            err.0
        );
    }

    #[test]
    fn unknown_at_attr_suggests_nearest() {
        // A near-miss on a known attribute name gets a did-you-mean hint.
        let err = parse("SELECT @objectAdress FROM X").expect_err("typo @attr should error");
        assert!(
            err.0.contains("did you mean `@objectAddress`?"),
            "expected an @objectAddress suggestion, got: {}",
            err.0
        );
    }

    #[test]
    fn missing_from_clause_is_hinted() {
        // `SELECT @objectId` (no FROM) hits end-of-input; hint the missing FROM.
        let err = parse("SELECT @objectId").expect_err("missing FROM should error");
        assert!(
            err.0.contains("FROM"),
            "expected a missing-FROM hint, got: {}",
            err.0
        );
    }

    #[test]
    fn blank_query_gives_actionable_message() {
        // An empty or whitespace-only query should explain what OQL to supply,
        // not the cryptic "unexpected end of input".
        for src in ["", "   ", "\n\t "] {
            let err = parse(src).expect_err("blank query should error");
            assert!(
                err.0.contains("empty query") && err.0.contains("SELECT"),
                "expected an actionable blank-query message, got: {}",
                err.0
            );
        }
    }

    #[test]
    fn with_cte_desugars_from_reference() {
        // B6b: `WITH t AS (…) SELECT … FROM t` now parses and the CTE
        // reference desugars to a FROM-subquery with the CTE name as alias.
        let q = parse("WITH t AS (SELECT @objectId FROM java.lang.Thread) SELECT COUNT(*) FROM t")
            .expect("WITH query should parse");
        assert!(
            matches!(&q.from, FromSource::Subquery(_)),
            "CTE reference must desugar to a subquery, got {:?}",
            q.from
        );
        assert_eq!(
            q.alias.as_deref(),
            Some("t"),
            "alias defaults to the CTE name"
        );
        assert_eq!(q.ctes.len(), 1);
        assert_eq!(q.ctes[0].name, "t");
    }

    #[test]
    fn with_cte_explicit_alias_and_non_cte_class_untouched() {
        // `FROM big b` keeps the explicit alias; a FROM class that is NOT a
        // CTE name stays a class reference.
        let q = parse(
            "WITH big AS (SELECT @objectId AS id FROM java.lang.Thread) \
             SELECT b.id FROM big b",
        )
        .expect("aliased CTE reference should parse");
        assert!(matches!(&q.from, FromSource::Subquery(_)));
        assert_eq!(q.alias.as_deref(), Some("b"));

        let q2 = parse(
            "WITH big AS (SELECT @objectId FROM java.lang.Thread) \
             SELECT COUNT(*) FROM java.lang.String",
        )
        .expect("non-CTE FROM stays a class");
        assert!(matches!(&q2.from, FromSource::Class(_)));
    }

    #[test]
    fn with_cte_chaining_rejected_and_union_branches() {
        // Chained CTEs would nest subqueries beyond one level — rejected with a
        // CTE-specific message at parse time.
        let err = parse(
            "WITH a AS (SELECT @objectId FROM java.lang.Thread), \
                    b AS (SELECT @objectId FROM a) \
             SELECT COUNT(*) FROM b",
        )
        .expect_err("chained CTEs must error");
        assert!(
            err.0.contains("chained CTEs are not supported"),
            "expected the chained-CTE message, got: {}",
            err.0
        );
        assert!(
            err.0.contains("CTE 'b' references another CTE"),
            "message must name the offending CTE, got: {}",
            err.0
        );

        // Non-chained multiple CTEs still work: each referenced only by the
        // main query.
        let q = parse(
            "WITH a AS (SELECT @objectId FROM java.lang.Thread), \
                    b AS (SELECT @objectId FROM java.lang.String) \
             SELECT COUNT(*) FROM a UNION ALL SELECT COUNT(*) FROM b",
        )
        .expect("independent CTEs should parse");
        assert_eq!(q.ctes.len(), 2);

        let q2 = parse(
            "WITH t AS (SELECT @objectId FROM java.lang.Thread) \
             SELECT COUNT(*) FROM t UNION ALL SELECT COUNT(*) FROM t",
        )
        .expect("CTE in UNION branches should parse");
        assert!(matches!(&q2.from, FromSource::Subquery(_)));
        assert!(
            q2.union_branches
                .iter()
                .all(|b| matches!(&b.from, FromSource::Subquery(_))),
            "UNION branch must also see the CTE"
        );
    }

    #[test]
    fn with_cte_structural_errors_are_actionable() {
        // Recursive CTE, duplicate names, and malformed clauses all produce
        // plain, actionable messages.
        let cases = [
            (
                "WITH t AS (SELECT * FROM t) SELECT * FROM t",
                "recursive CTE 't'",
            ),
            (
                "WITH t AS (SELECT @objectId FROM java.lang.Thread), t AS (SELECT @objectId FROM java.lang.String) SELECT * FROM t",
                "duplicate CTE name 't'",
            ),
            ("WITH t SELECT * FROM t", "expected AS after CTE name 't'"),
            (
                "WITH t AS (SELECT 1)",
                "missing the main query after the CTE list",
            ),
            ("WITH t AS (SELECT 1 SELECT * FROM t", "unbalanced '('"),
        ];
        for (src, want) in cases {
            let err = parse(src).expect_err("malformed WITH must error");
            assert!(
                err.0.contains(want),
                "expected '{want}' in error for {src:?}, got: {}",
                err.0
            );
        }
    }

    #[test]
    fn order_without_by_is_hinted() {
        // `ORDER @objectId` (missing BY) should hint `ORDER BY`.
        let err = parse("SELECT * FROM java.lang.Thread ORDER @objectId")
            .expect_err("ORDER without BY should error");
        assert!(
            err.0.contains("ORDER BY"),
            "expected an ORDER BY hint, got: {}",
            err.0
        );
    }

    #[test]
    fn missing_by_hint_helper_is_word_bounded() {
        // Positive: ORDER present, no BY.
        assert!(missing_by_hint("SELECT * FROM C ORDER x").is_some());
        // Negative: ORDER BY present.
        assert!(missing_by_hint("SELECT * FROM C ORDER BY x").is_none());
        // Negative: no ORDER at all.
        assert!(missing_by_hint("SELECT * FROM C").is_none());
        // Negative: `order` only as a substring must not count.
        assert!(missing_by_hint("SELECT reorder FROM C").is_none());
    }

    #[test]
    fn group_by_is_now_supported() {
        // Previously rejected; now parses successfully (planner validates semantics).
        let q = super::parse(
            "SELECT @displayName, COUNT(*) FROM java.lang.Thread GROUP BY @displayName",
        )
        .expect("GROUP BY should parse successfully");
        assert_eq!(q.group_by.len(), 1);
    }

    #[test]
    fn suggestion_never_echoes_the_found_token() {
        // A found token that already equals its nearest candidate must NOT
        // produce "did you mean `BY`?" when the token IS `BY`.
        assert_eq!(suggest_for_found(Some(&Token::Ident("BY".into()))), None);
        // But a genuine typo still suggests.
        assert_eq!(
            suggest_for_found(Some(&Token::Ident("SELCT".into()))).as_deref(),
            Some("SELECT")
        );
    }

    #[test]
    fn double_equals_is_hinted() {
        // `== ` is a common SQL-ism; OQL equality is a single `=`.
        let err = parse("SELECT * FROM java.lang.Thread WHERE @objectId == 1")
            .expect_err("== should error");
        assert!(
            err.0.contains('=') && err.0.to_lowercase().contains("equality"),
            "expected a `==` -> `=` hint, got: {}",
            err.0
        );
    }

    #[test]
    fn double_eq_hint_helper_detects_adjacent_eq() {
        // The byte offset of the SECOND `=` in `==` has a `=` immediately before.
        let src = "a == b";
        let second_eq = src.match_indices('=').nth(1).unwrap().0;
        assert!(double_eq_hint(src, second_eq).is_some());
        // A lone `=` (offset of the only `=`) has no preceding `=`.
        let src2 = "a = b";
        let eq = src2.find('=').unwrap();
        assert!(double_eq_hint(src2, eq).is_none());
    }

    #[test]
    fn missing_from_hint_helper_is_word_bounded() {
        // Positive: SELECT without FROM.
        assert!(missing_from_hint("SELECT @objectId").is_some());
        // Negative: FROM present.
        assert!(missing_from_hint("SELECT * FROM C").is_none());
        // Negative: `from` only as a substring of another word must not count.
        assert!(missing_from_hint("SELECT fromage FROM C").is_none());
        assert!(missing_from_hint("SELECT selection").is_some());
        // Negative: no SELECT at all.
        assert!(missing_from_hint("DELETE X").is_none());
    }

    #[test]
    fn unknown_function_call_suggests_nearest() {
        // `SUMM(` — a typo of the aggregate `SUM` — should suggest `SUM`
        // instead of the bare `unexpected LParen` that names the paren.
        let err = parse("SELECT SUMM(@usedHeapSize) FROM java.lang.Thread")
            .expect_err("SUMM is not a function");
        assert!(
            err.0.contains("did you mean") && err.0.contains("SUM"),
            "expected a SUM suggestion for SUMM(, got: {}",
            err.0
        );
    }

    #[test]
    fn unknown_call_hint_helper_finds_the_callee() {
        // The word immediately before `(` at the given byte offset is the callee.
        let src = "SELECT SUMM(x) FROM C";
        let lparen = src.find('(').unwrap();
        assert_eq!(unknown_call_hint(src, lparen).as_deref(), Some("SUM"));
        // A known function name yields no hint.
        let src2 = "SELECT COUNT(x) FROM C";
        let lp2 = src2.find('(').unwrap();
        assert!(unknown_call_hint(src2, lp2).is_none());
        // A wildly different name (no near match) yields no hint.
        let src3 = "SELECT zzzzzz(x) FROM C";
        let lp3 = src3.find('(').unwrap();
        assert!(unknown_call_hint(src3, lp3).is_none());
    }

    #[test]
    fn parse_stddev_aggregate() {
        let q = parse("SELECT STDDEV(@usedHeapSize) FROM C").expect("STDDEV should parse");
        assert_eq!(
            q.select,
            vec![agg(AggFunc::Stddev, attr_sel(Attr::UsedHeapSize))]
        );
    }

    #[test]
    fn parse_class_name_function() {
        let q = parse("SELECT CLASS_NAME(x) FROM C x").expect("CLASS_NAME should parse");
        assert_eq!(q.select, vec![attr_sel(Attr::ClassOf)]);
    }

    #[test]
    fn parse_prefixed_at_attr_in_where() {
        let q =
            parse("SELECT * FROM java.lang.String s WHERE s.@objectId = 0").expect("should parse");
        assert_eq!(
            q.where_,
            Some(cmp(Attr::ObjectId, CompareOp::Eq, Value::Int(0)))
        );
    }

    #[test]
    fn parse_prefixed_at_attr_alias_name_not_hardcoded() {
        let q = parse("SELECT obj.@objectId FROM java.lang.Object obj").expect("should parse");
        assert_eq!(q.select, vec![attr_sel(Attr::ObjectId)]);
    }

    #[test]
    fn parse_prefixed_at_attr_in_order_by() {
        let q = parse("SELECT * FROM java.lang.String s ORDER BY s.@retainedHeapSize DESC")
            .expect("should parse");
        assert_eq!(
            q.order_by.map(|o| o.keys.into_iter().next()),
            Some(Some((Expr::Attr(Attr::RetainedHeapSize), SortDir::Desc)))
        );
    }

    #[test]
    fn parse_like_operator() {
        let q = parse(r#"SELECT * FROM C WHERE name LIKE "m.*""#).unwrap();
        assert_eq!(
            q.where_.as_ref().unwrap(),
            &cmp(field_str("name"), CompareOp::Like, Value::Str("m.*".into()))
        );
    }

    #[test]
    fn parse_like_case_insensitive_keyword() {
        let q = parse(r#"SELECT * FROM C WHERE name like "m.*""#).unwrap();
        assert_eq!(
            q.where_.as_ref().unwrap(),
            &cmp(field_str("name"), CompareOp::Like, Value::Str("m.*".into()))
        );
    }

    #[test]
    fn parse_not_like_operator() {
        let q = parse(r#"SELECT * FROM C WHERE name NOT LIKE "m.*""#).unwrap();
        assert_eq!(
            q.where_.as_ref().unwrap(),
            &cmp(
                field_str("name"),
                CompareOp::NotLike,
                Value::Str("m.*".into())
            )
        );
    }

    #[test]
    fn parse_not_like_case_insensitive_keyword() {
        let q = parse(r#"SELECT * FROM C WHERE name not like "m.*""#).unwrap();
        assert_eq!(
            q.where_.as_ref().unwrap(),
            &cmp(
                field_str("name"),
                CompareOp::NotLike,
                Value::Str("m.*".into())
            )
        );
    }

    // CRITICAL DISAMBIGUATION: prefix `NOT` that wraps a whole predicate must
    // still parse as `Not(Compare{Eq})`, NOT be confused with the `NOT LIKE`
    // operator (which sits in operator position after an attribute LHS).
    #[test]
    fn parse_prefix_not_still_wraps_predicate() {
        let q = parse(r#"SELECT * FROM C WHERE NOT name = "x""#).unwrap();
        assert_eq!(
            q.where_.as_ref().unwrap(),
            &not(cmp(
                field_str("name"),
                CompareOp::Eq,
                Value::Str("x".into())
            ))
        );
    }

    // Prefix NOT wrapping a LIKE compare — `NOT (name LIKE "x")`, distinct from
    // `name NOT LIKE "x"`. Both are valid but structurally different.
    #[test]
    fn parse_prefix_not_wrapping_like() {
        let q = parse(r#"SELECT * FROM C WHERE NOT name LIKE "m.*""#).unwrap();
        assert_eq!(
            q.where_.as_ref().unwrap(),
            &not(cmp(
                field_str("name"),
                CompareOp::Like,
                Value::Str("m.*".into())
            ))
        );
    }

    #[test]
    fn parse_like_combines_with_and() {
        let q = parse(r#"SELECT * FROM C WHERE name LIKE "m.*" AND id = 1"#).unwrap();
        assert_eq!(
            q.where_.as_ref().unwrap(),
            &and(
                cmp(field_str("name"), CompareOp::Like, Value::Str("m.*".into())),
                cmp(field("id"), CompareOp::Eq, Value::Int(1))
            )
        );
    }

    // small helper: fluent DISTINCT flip for the ast_cases table
    trait TapDistinct {
        fn tap_distinct(self) -> Self;
    }
    impl TapDistinct for Query {
        fn tap_distinct(mut self) -> Self {
            self.distinct = true;
            self
        }
    }

    // ============================================================
    // toString(s) parser AST tests (MAT gap #3)
    // ============================================================

    /// `SELECT toString(s) FROM java.lang.String s` must parse so the single
    /// SELECT item is exactly `SelectItem::ToString("s")`.
    #[test]
    fn parse_tostring_select_item() {
        let q = parse("SELECT toString(s) FROM java.lang.String s").unwrap();
        assert_eq!(q.select.len(), 1);
        match &q.select[0] {
            SelectItem::ToString(alias) => assert_eq!(alias, "s"),
            other => panic!("expected SelectItem::ToString(\"s\"), got {other:?}"),
        }
        assert_eq!(q.alias.as_deref(), Some("s"));
    }

    /// `SELECT * FROM java.lang.String s WHERE toString(s) LIKE "java.*"` must
    /// parse so the WHERE predicate is exactly `Compare { lhs: Attr::ToString("s"),
    /// op: CompareOp::Like, rhs: Value::Str("java.*") }`.
    #[test]
    fn parse_tostring_in_where_like() {
        let q =
            parse(r#"SELECT * FROM java.lang.String s WHERE toString(s) LIKE "java.*""#).unwrap();
        match q.where_.as_ref().unwrap() {
            Predicate::Compare { lhs, op, rhs } => {
                assert_eq!(
                    lhs.as_attr().expect("Compare lhs is Expr::Attr"),
                    &Attr::ToString("s".into()),
                    "WHERE LHS must be Attr::ToString(\"s\")"
                );
                assert_eq!(*op, CompareOp::Like, "operator must be Like");
                assert_eq!(
                    rhs.as_lit().expect("Compare rhs is Expr::Lit"),
                    &Value::Str("java.*".into()),
                    "RHS must be Str(\"java.*\")"
                );
            }
            other => panic!("expected Compare predicate, got {other:?}"),
        }
    }

    /// Pin the behavior of bare `toString` (without parens/arg) in a SELECT.
    /// The parser treats `toString` NOT followed by `(` as a plain field name
    /// `Attr::Field("toString")`, since the `dom_fn` combinator is contextual:
    /// it only fires when the identifier is immediately followed by `(`.
    #[test]
    fn parse_bare_tostring_without_parens_is_field_not_function() {
        let q = parse("SELECT toString FROM java.lang.String").unwrap();
        assert_eq!(q.select.len(), 1);
        match &q.select[0] {
            SelectItem::Attr(Attr::Field(name)) => assert_eq!(name, "toString"),
            other => panic!(
                "bare `toString` without parens must be Attr::Field(\"toString\"), got {other:?}"
            ),
        }
    }

    /// `toString()` — parens but NO alias argument — must be a parse error with
    /// an actionable message naming the function and the required argument form.
    #[test]
    fn parse_tostring_requires_alias_arg() {
        let err = parse("SELECT toString() FROM java.lang.String s").unwrap_err();
        assert!(
            err.to_string().contains("toString(x) requires"),
            "expected actionable error, got: {err}"
        );
    }

    /// `toString` is case-insensitive: `TOSTRING(s)` and `ToString(s)` both
    /// parse identically to `toString(s)`.
    #[test]
    fn parse_tostring_case_insensitive() {
        for variant in &["TOSTRING(s)", "ToString(s)", "tostring(s)"] {
            let src = format!("SELECT {variant} FROM java.lang.String s");
            let q = parse(&src).unwrap_or_else(|e| panic!("parse failed for {src:?}: {e}"));
            match &q.select[0] {
                SelectItem::ToString(alias) => assert_eq!(alias, "s", "for {variant}"),
                other => panic!("expected ToString for {variant}, got {other:?}"),
            }
        }
    }

    // ============================================================
    // Group — FROM OBJECTS keyword (MAT gap: 266 occurrences in OQLTest.java)
    // ============================================================

    /// `SELECT * FROM OBJECTS java.lang.String` must parse to the SAME AST as
    /// `SELECT * FROM java.lang.String` — OBJECTS is a no-op marker.
    #[test]
    fn from_objects_bare_class_parses() {
        let with_objects = parse("SELECT * FROM OBJECTS java.lang.String").unwrap();
        let without = parse("SELECT * FROM java.lang.String").unwrap();
        assert_eq!(
            with_objects.from, without.from,
            "FROM OBJECTS <class> must produce identical FROM as FROM <class>"
        );
    }

    /// The class_name and is_regex fields must be correct after OBJECTS.
    #[test]
    fn from_objects_class_name_and_is_regex() {
        let q = parse("SELECT * FROM OBJECTS java.lang.String").unwrap();
        let spec = q.from.class_spec().expect("expected class source");
        assert_eq!(
            spec.class_name, "java.lang.String",
            "class_name must be java.lang.String after OBJECTS"
        );
        assert!(
            !spec.is_regex,
            "bare-ident after OBJECTS must not be is_regex"
        );
        assert!(!spec.instanceof, "OBJECTS alone must not set instanceof");
    }

    /// `SELECT COUNT(*) FROM OBJECTS java.lang.String` — the most common MAT form.
    #[test]
    fn from_objects_count_star_parses() {
        let q = parse("SELECT COUNT(*) FROM OBJECTS java.lang.String").unwrap();
        assert_eq!(
            q.from.class_name(),
            "java.lang.String",
            "FROM OBJECTS class_name must be java.lang.String"
        );
    }

    /// `FROM OBJECTS` is case-insensitive: `from objects` and `FROM OBJECTS` both work.
    #[test]
    fn from_objects_case_insensitive() {
        for variant in &[
            "SELECT * FROM OBJECTS java.lang.String",
            "SELECT * FROM objects java.lang.String",
            "SELECT * FROM Objects java.lang.String",
        ] {
            let q = parse(variant).unwrap_or_else(|e| panic!("parse failed for {variant:?}: {e}"));
            assert_eq!(
                q.from.class_name(),
                "java.lang.String",
                "FROM {variant} must yield class java.lang.String"
            );
        }
    }

    /// `FROM OBJECTS ( <subquery> )` — OBJECTS before a parenthesized subquery.
    #[test]
    fn from_objects_subquery_parses() {
        let q = parse("SELECT * FROM OBJECTS ( SELECT * FROM java.lang.String )").unwrap();
        match &q.from {
            FromSource::Subquery(inner) => {
                assert_eq!(
                    inner.from.class_name(),
                    "java.lang.String",
                    "inner subquery must have class java.lang.String"
                );
            }
            other => panic!("expected FromSource::Subquery after OBJECTS, got {other:?}"),
        }
    }

    /// `FROM OBJECTS "java\.lang\..*"` — quoted/regex class after OBJECTS must still
    /// set is_regex = true.
    #[test]
    fn from_objects_quoted_regex_sets_is_regex() {
        let q = parse(r#"SELECT * FROM OBJECTS "java\.lang\..*""#).unwrap();
        let spec = q.from.class_spec().expect("expected class source");
        assert!(
            spec.is_regex,
            "quoted class after OBJECTS must set is_regex = true"
        );
        assert_eq!(spec.class_name, r"java\.lang\..*");
    }

    /// `FROM OBJECTS java.lang.String` with an alias — alias is correctly captured.
    #[test]
    fn from_objects_with_alias() {
        let q = parse("SELECT s FROM OBJECTS java.lang.String s").unwrap();
        assert_eq!(q.from.class_name(), "java.lang.String");
        assert_eq!(q.alias.as_deref(), Some("s"));
    }

    /// FROM OBJECTS INSTANCEOF: accepted as no-op (OBJECTS consumed first, then
    /// INSTANCEOF sets its flag). Eclipse MAT rejects this combination, but chumsky
    /// has no clean combinator path to reject it. This test pins the accepted behavior.
    #[test]
    fn from_objects_instanceof_is_accepted_as_noop() {
        let result = parse("SELECT * FROM OBJECTS INSTANCEOF java.lang.String");
        match result {
            Ok(q) => {
                assert_eq!(
                    q.from.class_name(),
                    "java.lang.String",
                    "FROM OBJECTS INSTANCEOF: class must be java.lang.String"
                );
                assert!(
                    q.from.instanceof(),
                    "FROM OBJECTS INSTANCEOF: instanceof flag must be set"
                );
            }
            Err(e) => {
                panic!(
                    "FROM OBJECTS INSTANCEOF currently accepted as no-op, \
                     but got parse error: {e}\n\
                     If you intentionally added rejection, update this test to \
                     assert the actionable error message."
                );
            }
        }
    }

    /// A bare `objects` used as a WHERE field must still work — RESERVED only blocks
    /// the alias slot, not predicate fields (which use `any_ident()`).
    #[test]
    fn objects_as_where_field_still_parses() {
        // `objects` used as a plain field name in WHERE is not affected by RESERVED.
        let q = parse("SELECT * FROM C WHERE objects = 1").unwrap();
        match q.where_.as_ref().unwrap() {
            Predicate::Compare { lhs, .. } => {
                assert_eq!(
                    lhs.as_attr().expect("Compare lhs is Expr::Attr"),
                    &Attr::Field("objects".into()),
                    "objects as a WHERE field must parse as Attr::Field(\"objects\")"
                );
            }
            other => panic!("expected Compare predicate, got {other:?}"),
        }
    }

    /// OBJECTS must appear in the RESERVED array — it should never be offered as
    /// a class-name or alias completion.
    #[test]
    fn objects_is_in_reserved() {
        assert!(
            RESERVED.iter().any(|&r| r.eq_ignore_ascii_case("OBJECTS")),
            "OBJECTS must be in RESERVED (guards alias-position and completion drift)"
        );
        assert!(
            is_reserved("OBJECTS"),
            "is_reserved(\"OBJECTS\") must return true"
        );
        assert!(
            is_reserved("objects"),
            "is_reserved is case-insensitive; must return true for \"objects\""
        );
    }

    /// `FROM OBJECTS` with a glob class pattern — should work identically to bare FROM.
    #[test]
    fn from_objects_glob_class_parses() {
        let with_objects = parse("SELECT * FROM OBJECTS java.util.*").unwrap();
        let without = parse("SELECT * FROM java.util.*").unwrap();
        assert_eq!(
            with_objects.from, without.from,
            "FROM OBJECTS glob must produce identical FROM as FROM glob"
        );
    }

    // ============================================================
    // Group — FROM OBJECTS OF CLASS (MAT instanceof alias)
    // ============================================================

    /// `SELECT * FROM OBJECTS OF CLASS java.lang.Thread` must set instanceof=true.
    #[test]
    fn from_objects_of_class_sets_instanceof() {
        let q = parse("SELECT * FROM OBJECTS OF CLASS java.lang.Thread").unwrap();
        let spec = q.from.class_spec().expect("expected class source");
        assert!(
            spec.instanceof,
            "FROM OBJECTS OF CLASS must set instanceof = true"
        );
        assert_eq!(spec.class_name, "java.lang.Thread");
        assert!(!spec.is_regex);
    }

    /// `FROM OBJECTS OF CLASS X` must produce the same AST as `FROM INSTANCEOF X`.
    #[test]
    fn from_objects_of_class_same_as_instanceof() {
        let via_objects_of_class =
            parse("SELECT * FROM OBJECTS OF CLASS java.lang.Thread").unwrap();
        let via_instanceof = parse("SELECT * FROM INSTANCEOF java.lang.Thread").unwrap();
        assert_eq!(
            via_objects_of_class.from, via_instanceof.from,
            "FROM OBJECTS OF CLASS and FROM INSTANCEOF must produce the same AST"
        );
    }

    /// `SELECT COUNT(*) FROM OBJECTS OF CLASS java.lang.Runnable` — common MAT form.
    #[test]
    fn from_objects_of_class_count_star() {
        let q = parse("SELECT COUNT(*) FROM OBJECTS OF CLASS java.lang.Runnable").unwrap();
        let spec = q.from.class_spec().expect("expected class source");
        assert!(spec.instanceof);
        assert_eq!(spec.class_name, "java.lang.Runnable");
    }

    /// `from objects of class` is case-insensitive.
    #[test]
    fn from_objects_of_class_case_insensitive() {
        for variant in &[
            "SELECT * FROM OBJECTS OF CLASS java.lang.Thread",
            "SELECT * FROM objects of class java.lang.Thread",
            "SELECT * FROM Objects Of Class java.lang.Thread",
        ] {
            let q = parse(variant).unwrap_or_else(|e| panic!("parse failed for {variant:?}: {e}"));
            let spec = q.from.class_spec().expect("expected class source");
            assert!(spec.instanceof, "{variant} must set instanceof");
            assert_eq!(spec.class_name, "java.lang.Thread");
        }
    }

    /// Existing `FROM OBJECTS <class>` (no `OF CLASS`) must still work as before (no instanceof).
    #[test]
    fn from_objects_bare_still_no_instanceof() {
        let q = parse("SELECT * FROM OBJECTS java.lang.String").unwrap();
        let spec = q.from.class_spec().expect("expected class source");
        assert!(
            !spec.instanceof,
            "FROM OBJECTS alone must not set instanceof"
        );
        assert_eq!(spec.class_name, "java.lang.String");
    }

    // ============================================================
    // Group N — AS <name> column alias tests
    // ============================================================

    /// 1. Bare-ident alias on a dotted-attr select item.
    #[test]
    fn alias_bare_ident_on_attr() {
        let q = parse("SELECT s.@objectId AS foo FROM java.lang.String s").unwrap();
        assert_eq!(q.select_aliases.len(), 1);
        assert_eq!(q.select_aliases[0].as_deref(), Some("foo"));
        assert_eq!(q.select, vec![SelectItem::Attr(Attr::ObjectId)]);
    }

    /// 2. Quoted alias name.
    #[test]
    fn alias_quoted_string() {
        let q = parse(r#"SELECT @usedHeapSize AS "size" FROM java.lang.String"#).unwrap();
        assert_eq!(q.select_aliases[0].as_deref(), Some("size"));
        assert_eq!(q.select, vec![SelectItem::Attr(Attr::UsedHeapSize)]);
    }

    /// 3. REGRESSION: `SELECT s AS RETAINED SET FROM ...` must NOT treat
    ///    RETAINED as an alias — retained_set must be true and select == [s].
    #[test]
    fn alias_as_retained_set_regression() {
        let q = parse("SELECT s AS RETAINED SET FROM java.lang.String s").unwrap();
        assert!(
            q.retained_set,
            "retained_set must be true when AS RETAINED SET is used"
        );
        // After the bare-alias fix, `s` (the FROM alias) rewrites to Star.
        assert_eq!(
            q.select,
            vec![SelectItem::Star],
            "select must be [Star] — bare alias s rewrites to Star"
        );
        assert_eq!(
            q.select_aliases[0], None,
            "item must carry no alias (RETAINED was not consumed as alias name)"
        );
    }

    /// 3b. Case-insensitive RETAINED guard: lower-case `as retained set` also
    ///     must not be treated as an alias.
    #[test]
    fn alias_as_retained_set_case_insensitive_regression() {
        let q = parse("SELECT s as retained set FROM java.lang.String s").unwrap();
        assert!(q.retained_set);
        assert_eq!(q.select_aliases[0], None);
    }

    /// 4. Alias on aggregate.
    #[test]
    fn alias_on_aggregate() {
        let q = parse("SELECT COUNT(*) AS n FROM java.lang.String").unwrap();
        assert_eq!(q.select_aliases[0].as_deref(), Some("n"));
        assert!(
            matches!(
                &q.select[0],
                SelectItem::Aggregate {
                    func: AggFunc::Count,
                    ..
                }
            ),
            "select must be COUNT(*)"
        );
    }

    /// 5. No alias → select_aliases entry is None; derived name unchanged.
    #[test]
    fn no_alias_means_none() {
        let q = parse("SELECT @objectId FROM java.lang.String").unwrap();
        assert_eq!(q.select_aliases.len(), 1);
        assert_eq!(q.select_aliases[0], None);
    }

    /// 6. Cross-phase attr (@retainedHeapSize) can still be aliased.
    #[test]
    fn alias_on_retained_heap_size() {
        let q = parse("SELECT @retainedHeapSize AS r FROM java.lang.String").unwrap();
        assert_eq!(q.select_aliases[0].as_deref(), Some("r"));
        assert_eq!(q.select, vec![SelectItem::Attr(Attr::RetainedHeapSize)]);
    }

    /// Multiple aliased columns in one SELECT.
    #[test]
    fn multiple_aliased_columns() {
        let q =
            parse("SELECT @objectId AS id, @usedHeapSize AS bytes FROM java.lang.String").unwrap();
        assert_eq!(q.select_aliases.len(), 2);
        assert_eq!(q.select_aliases[0].as_deref(), Some("id"));
        assert_eq!(q.select_aliases[1].as_deref(), Some("bytes"));
    }

    /// Mixed: first column has alias, second does not.
    #[test]
    fn mixed_aliased_and_plain_columns() {
        let q = parse("SELECT @objectId AS id, @usedHeapSize FROM java.lang.String").unwrap();
        assert_eq!(q.select_aliases[0].as_deref(), Some("id"));
        assert_eq!(q.select_aliases[1], None);
    }

    /// Alias combined with ORDER BY.
    #[test]
    fn alias_combined_with_order_by() {
        let q = parse(
            "SELECT @usedHeapSize AS bytes FROM java.lang.String ORDER BY @usedHeapSize DESC",
        )
        .unwrap();
        assert_eq!(q.select_aliases[0].as_deref(), Some("bytes"));
        assert!(q.order_by.is_some());
    }

    /// Alias after a `path(a,b)` item.
    #[test]
    fn alias_on_path_item() {
        let q = parse("SELECT path(s, java.lang.Object) AS p FROM java.lang.String s").unwrap();
        assert_eq!(q.select_aliases[0].as_deref(), Some("p"));
        assert!(matches!(&q.select[0], SelectItem::Path { .. }));
    }

    /// AS with a quoted name that looks like a reserved word.
    #[test]
    fn alias_quoted_reserved_word_name() {
        let q = parse(r#"SELECT * AS "FROM" FROM java.lang.String"#).unwrap();
        assert_eq!(q.select_aliases[0].as_deref(), Some("FROM"));
    }

    /// UNION: alias on head branch is present; tail branch alias is independent.
    #[test]
    fn alias_union_head_branch_preserved() {
        let q =
            parse("SELECT @objectId AS id FROM java.lang.String UNION SELECT @objectId FROM java.lang.Object")
                .unwrap();
        assert_eq!(q.select_aliases[0].as_deref(), Some("id"));
        // tail branch has no alias
        assert_eq!(q.union_branches[0].select_aliases[0], None);
    }

    /// select_aliases vec is always the same length as select vec.
    #[test]
    fn select_aliases_length_matches_select() {
        let queries = [
            "SELECT * FROM C",
            "SELECT @objectId, @usedHeapSize FROM C",
            "SELECT COUNT(*) AS n, SUM(@usedHeapSize) AS total FROM C",
        ];
        for oql in &queries {
            let q = parse(oql).unwrap();
            assert_eq!(
                q.select.len(),
                q.select_aliases.len(),
                "select_aliases length mismatch for: {oql}"
            );
        }
    }

    // ============================================================
    // Group: SELECT OBJECTS + leading AS RETAINED SET (Task 3)
    // ============================================================

    /// 1. SELECT OBJECTS <s> is a no-op projection marker: parses, select == [Star]
    ///    because `s` is the FROM alias and rewrites to Star.
    #[test]
    fn select_objects_is_noop() {
        let q = parse("SELECT OBJECTS s FROM java.lang.String s").unwrap();
        assert_eq!(
            q.select,
            vec![SelectItem::Star],
            "OBJECTS must be a no-op: select must be [Star] (bare alias rewrites to Star)"
        );
        assert!(!q.retained_set, "OBJECTS must not set retained_set");
        assert!(!q.distinct, "OBJECTS must not set distinct");
    }

    /// 2. Leading AS RETAINED SET: SELECT AS RETAINED SET s FROM ...
    #[test]
    fn leading_as_retained_set() {
        let q = parse("SELECT AS RETAINED SET s FROM java.lang.String s").unwrap();
        assert!(
            q.retained_set,
            "leading AS RETAINED SET must set retained_set"
        );
        // bare alias `s` rewrites to Star after the SW-1 fix
        assert_eq!(
            q.select,
            vec![SelectItem::Star],
            "select must be [Star] with leading retained (bare alias rewrites)"
        );
    }

    /// 3. SELECT OBJECTS produces the SAME select vec as SELECT (no OBJECTS).
    #[test]
    fn select_objects_same_as_select() {
        let with_objects = parse("SELECT OBJECTS s FROM java.lang.String s").unwrap();
        let without_objects = parse("SELECT s FROM java.lang.String s").unwrap();
        assert_eq!(
            with_objects.select, without_objects.select,
            "OBJECTS must be a pure no-op: selects must be identical"
        );
        assert_eq!(
            with_objects.retained_set, without_objects.retained_set,
            "OBJECTS must not change retained_set"
        );
        assert_eq!(
            with_objects.distinct, without_objects.distinct,
            "OBJECTS must not change distinct"
        );
    }

    /// 4. REGRESSION: trailing AS RETAINED SET still parses.
    #[test]
    fn trailing_as_retained_set_regression() {
        let q = parse("SELECT s AS RETAINED SET FROM java.lang.String s").unwrap();
        assert!(
            q.retained_set,
            "trailing AS RETAINED SET must still set retained_set"
        );
        // bare alias `s` rewrites to Star after the SW-1 fix
        assert_eq!(
            q.select,
            vec![SelectItem::Star],
            "select must be [Star] for trailing form (bare alias rewrites)"
        );
    }

    /// 5. Leading AS RETAINED without SET shares the actionable error message.
    #[test]
    fn leading_as_retained_missing_set_errors() {
        let err = parse("SELECT AS RETAINED s FROM java.lang.String s").unwrap_err();
        assert!(
            err.to_string().contains("expected SET after 'AS RETAINED'"),
            "leading missing-SET error must be actionable, got: {err}"
        );
    }

    /// 6. SELECT DISTINCT OBJECTS: both DISTINCT and OBJECTS together.
    #[test]
    fn select_distinct_objects() {
        let q = parse("SELECT DISTINCT OBJECTS s FROM java.lang.String s").unwrap();
        assert!(q.distinct, "distinct must be true");
        // bare alias `s` rewrites to Star after the SW-1 fix
        assert_eq!(
            q.select,
            vec![SelectItem::Star],
            "select must be [Star] with DISTINCT OBJECTS (bare alias rewrites)"
        );
        assert!(!q.retained_set);
    }

    /// 7. Leading AS RETAINED SET + OBJECTS before select list.
    #[test]
    fn leading_as_retained_set_objects() {
        let q = parse("SELECT AS RETAINED SET OBJECTS s FROM java.lang.String s").unwrap();
        assert!(
            q.retained_set,
            "retained_set must be true with leading AS RETAINED SET OBJECTS"
        );
        // bare alias `s` rewrites to Star after the SW-1 fix
        assert_eq!(q.select, vec![SelectItem::Star],);
    }

    /// 8. Case-insensitive: `select objects s from java.lang.String s` parses.
    #[test]
    fn select_objects_case_insensitive() {
        let q = parse("select objects s from java.lang.String s").unwrap();
        // bare alias `s` rewrites to Star after the SW-1 fix
        assert_eq!(q.select, vec![SelectItem::Star],);
    }

    /// 9. Leading + trailing both present: SELECT AS RETAINED SET s AS RETAINED SET FROM ...
    ///    Both set retained_set=true; combined result is true.
    #[test]
    fn leading_and_trailing_as_retained_set_both_true() {
        let q = parse("SELECT AS RETAINED SET s AS RETAINED SET FROM java.lang.String s")
            .expect("leading + trailing AS RETAINED SET must parse Ok");
        assert!(
            q.retained_set,
            "when both leading and trailing present, retained_set must be true"
        );
    }

    /// 10. OBJECTS before an aggregate: SELECT OBJECTS COUNT(*) FROM C
    ///     Pin the observed accept/reject behaviour.
    #[test]
    fn select_objects_before_aggregate() {
        let q = parse("SELECT OBJECTS COUNT(*) FROM java.lang.String")
            .expect("OBJECTS before aggregate must parse Ok");
        assert!(
            matches!(
                &q.select[0],
                SelectItem::Aggregate {
                    func: AggFunc::Count,
                    ..
                }
            ),
            "COUNT(*) after OBJECTS must still parse as aggregate"
        );
    }

    /// 11. SELECT OBJECTS * (star after OBJECTS).
    #[test]
    fn select_objects_star() {
        let q = parse("SELECT OBJECTS * FROM java.lang.String").unwrap();
        assert_eq!(q.select, vec![SelectItem::Star]);
    }

    /// 12. SELECT DISTINCT AS RETAINED SET: distinct + leading retained together.
    #[test]
    fn select_distinct_as_retained_set_leading() {
        let q = parse("SELECT DISTINCT AS RETAINED SET s FROM java.lang.String s").unwrap();
        assert!(q.distinct, "distinct must be true");
        assert!(q.retained_set, "retained_set must be true");
        // bare alias `s` rewrites to Star after the SW-1 fix
        assert_eq!(q.select, vec![SelectItem::Star],);
    }

    /// 13. SELECT AS RETAINED SET DISTINCT (wrong order) — pin reject behaviour.
    #[test]
    fn select_as_retained_set_distinct_wrong_order_pinned() {
        // DISTINCT must come before AS RETAINED SET in this grammar.
        // `SELECT AS RETAINED SET DISTINCT s` is not accepted.
        let r = parse("SELECT AS RETAINED SET DISTINCT s FROM java.lang.String s");
        // Pin: this does NOT parse successfully (DISTINCT is consumed as the select
        // expression item, or the grammar rejects it).
        // Either an error, or `distinct` is NOT set on the query.
        if let Ok(q) = r {
            assert!(
                !q.distinct,
                "DISTINCT after AS RETAINED SET should NOT set distinct flag (wrong order)"
            );
        }
        // If it errors, that is also correct behaviour — wrong order is not supported.
    }

    // ============================================================
    // Group: arithmetic expression grammar (Task 3)
    // ============================================================

    fn parse_one(s: &str) -> Query {
        super::parse(s).unwrap_or_else(|e| panic!("parse failed for {s:?}: {}", e.0))
    }

    #[test]
    fn arithmetic_precedence_mul_binds_tighter_than_add() {
        let q = parse_one("SELECT @usedHeapSize + @length * 2 FROM C");
        match &q.select[0] {
            SelectItem::Expr(e) => match e.as_ref() {
                Expr::Binary {
                    op: ArithOp::Add,
                    lhs,
                    rhs,
                } => {
                    assert!(matches!(lhs.as_ref(), Expr::Attr(_)));
                    assert!(matches!(
                        rhs.as_ref(),
                        Expr::Binary {
                            op: ArithOp::Mul,
                            ..
                        }
                    ));
                }
                other => panic!("expected Add root, got {other:?}"),
            },
            other => panic!("expected Expr item, got {other:?}"),
        }
    }

    #[test]
    fn arithmetic_parens_override_precedence() {
        let q = parse_one("SELECT (@usedHeapSize + @length) * 2 FROM C");
        match &q.select[0] {
            SelectItem::Expr(e) => assert!(matches!(
                e.as_ref(),
                Expr::Binary {
                    op: ArithOp::Mul,
                    ..
                }
            )),
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn unary_minus_on_attr_parses() {
        let q = parse_one("SELECT -@usedHeapSize FROM C");
        match &q.select[0] {
            SelectItem::Expr(e) => assert!(matches!(
                e.as_ref(),
                Expr::Unary {
                    op: UnaryOp::Neg,
                    ..
                }
            )),
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn lone_star_stays_select_star_not_multiply() {
        let q = parse_one("SELECT * FROM C");
        assert_eq!(q.select, vec![SelectItem::Star]);
    }

    #[test]
    fn bare_attr_folds_to_attr_item_not_expr() {
        let q = parse_one("SELECT @usedHeapSize FROM C");
        assert_eq!(q.select, vec![SelectItem::Attr(Attr::UsedHeapSize)]);
    }

    #[test]
    fn where_arithmetic_both_sides() {
        let q = parse_one("SELECT * FROM C WHERE @usedHeapSize / 8 > @length + 1");
        match q.where_.unwrap() {
            Predicate::Compare {
                lhs,
                op: CompareOp::Gt,
                rhs,
            } => {
                assert!(matches!(
                    lhs,
                    Expr::Binary {
                        op: ArithOp::Div,
                        ..
                    }
                ));
                assert!(matches!(
                    rhs,
                    Expr::Binary {
                        op: ArithOp::Add,
                        ..
                    }
                ));
            }
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn where_plain_compare_folds_to_leaf_exprs() {
        let q = parse_one("SELECT * FROM C WHERE @usedHeapSize > 100");
        match q.where_.unwrap() {
            Predicate::Compare {
                lhs,
                op: CompareOp::Gt,
                rhs,
            } => {
                assert_eq!(lhs, Expr::Attr(Attr::UsedHeapSize));
                assert_eq!(rhs, Expr::Lit(Value::Int(100)));
            }
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn negative_literal_folds_via_unary() {
        let q = parse_one("SELECT * FROM C WHERE delta = -5");
        match q.where_.unwrap() {
            Predicate::Compare { rhs, .. } => assert_eq!(rhs, Expr::Lit(Value::Int(-5))),
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn like_rhs_must_be_string_literal() {
        let err = super::parse("SELECT * FROM C WHERE name LIKE @a + 1").unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.to_lowercase().contains("like"),
            "error should mention LIKE: {msg}"
        );
    }

    // ============================================================
    // Group: bare-alias rewrite in SELECT (SW-1 / SW-3 fix)
    // ============================================================

    /// `SELECT s FROM java.lang.String s` — the bare alias `s` must rewrite to
    /// `SelectItem::Star` (project the object itself), not `Attr::Field("s")`.
    #[test]
    fn bare_alias_in_select_rewrites_to_star() {
        let q = parse_one("SELECT s FROM java.lang.String s");
        assert_eq!(
            q.select,
            vec![SelectItem::Star],
            "bare alias s must rewrite to Star, got {:?}",
            q.select
        );
    }

    /// `SELECT COUNT(s) FROM java.lang.String s` — the aggregate arg `s` must
    /// also rewrite to `Star` so COUNT(s) becomes COUNT(*) semantics.
    #[test]
    fn bare_alias_in_count_arg_rewrites_to_star() {
        let q = parse_one("SELECT COUNT(s) FROM java.lang.String s");
        match &q.select[0] {
            SelectItem::Aggregate {
                func: AggFunc::Count,
                arg,
                ..
            } => {
                assert_eq!(
                    arg.as_ref(),
                    &SelectItem::Star,
                    "COUNT(s) arg must rewrite to Star, got {:?}",
                    arg
                );
            }
            other => panic!("expected COUNT aggregate, got {other:?}"),
        }
    }

    /// REGRESSION: `SELECT s.count FROM java.lang.String s` — dotted path must
    /// NOT be affected; it should normalize to `Attr::Field("count")`.
    #[test]
    fn dotted_alias_field_is_not_rewritten_to_star() {
        let q = parse_one("SELECT s.count FROM java.lang.String s");
        assert_eq!(
            q.select,
            vec![SelectItem::Attr(Attr::Field("count".into()))],
            "s.count must normalize to Field(\"count\"), got {:?}",
            q.select
        );
    }

    /// REGRESSION: `SELECT count FROM java.lang.String s` — a bare name that is
    /// NOT the alias must stay `Attr::Field("count")`.
    #[test]
    fn bare_non_alias_field_stays_field() {
        let q = parse_one("SELECT count FROM java.lang.String s");
        assert_eq!(
            q.select,
            vec![SelectItem::Attr(Attr::Field("count".into()))],
            "bare non-alias field must stay Field(\"count\"), got {:?}",
            q.select
        );
    }

    /// The alias-qualified `@attr` form (`s.@objectId`) still produces
    /// `Attr::ObjectId` — not affected by the bare-alias rewrite.
    #[test]
    fn alias_qualified_at_attr_still_works() {
        let q = parse_one("SELECT s.@objectId FROM java.lang.String s");
        assert_eq!(
            q.select,
            vec![SelectItem::Attr(Attr::ObjectId)],
            "s.@objectId must remain Attr::ObjectId, got {:?}",
            q.select
        );
    }

    /// Multiple columns: bare alias plus a real attr.  Only the alias column
    /// should become Star; the real attr stays untouched.
    #[test]
    fn bare_alias_mixed_columns_only_alias_rewrites() {
        let q = parse_one("SELECT s, @usedHeapSize FROM java.lang.String s");
        assert_eq!(q.select.len(), 2, "must have 2 columns");
        assert_eq!(
            q.select[0],
            SelectItem::Star,
            "first column (alias) must be Star"
        );
        assert_eq!(
            q.select[1],
            SelectItem::Attr(Attr::UsedHeapSize),
            "second column must be @usedHeapSize"
        );
    }

    /// SUM(s) on an object alias is nonsensical but must not crash; arg rewrites to Star.
    #[test]
    fn bare_alias_in_sum_arg_rewrites_to_star() {
        let q = parse_one("SELECT SUM(s) FROM java.lang.String s");
        match &q.select[0] {
            SelectItem::Aggregate {
                func: AggFunc::Sum,
                arg,
                ..
            } => {
                assert_eq!(
                    arg.as_ref(),
                    &SelectItem::Star,
                    "SUM(s) arg must rewrite to Star, got {:?}",
                    arg
                );
            }
            other => panic!("expected SUM aggregate, got {other:?}"),
        }
    }

    // ============================================================
    // Group N — numeric-literal grammar (hex/octal/long/char/float suffixes)
    // ============================================================

    #[test]
    fn lex_numeric_literal_forms() {
        use super::Token::*;
        let toks = |s: &str| {
            super::tokenize_spanned(s)
                .unwrap()
                .into_iter()
                .map(|(t, _)| t)
                .collect::<Vec<_>>()
        };
        assert_eq!(toks("100"), vec![Int(100)]);
        assert_eq!(toks("100L"), vec![Int(100)]);
        assert_eq!(toks("100l"), vec![Int(100)]);
        // Hex literals lex as `HexInt` since the `FROM OBJECTS <seed>` split:
        // a hex form (`0x1295e2f8`) is a heap ADDRESS (is_addr=true), a decimal
        // form is a dense index (is_addr=false) — the token distinction is what
        // makes the FromSource::Object parse able to tell them apart.
        assert_eq!(toks("0xFF"), vec![HexInt(255)]);
        assert_eq!(toks("0Xff"), vec![HexInt(255)]);
        assert_eq!(toks("0xFFL"), vec![HexInt(255)]);
        assert_eq!(toks("0144"), vec![Int(100)]);
        assert_eq!(toks("0144L"), vec![Int(100)]);
        assert_eq!(toks("0"), vec![Int(0)]);
        assert_eq!(toks("08"), vec![Int(8)]); // lenient: not octal, plain decimal
        assert_eq!(toks("'a'"), vec![Int(97)]);
        assert_eq!(toks("1.5"), vec![Float(1.5)]);
        assert_eq!(toks("7."), vec![Float(7.0)]);
        assert_eq!(toks("1.5F"), vec![Float(1.5)]);
        assert_eq!(toks("2.0D"), vec![Float(2.0)]);
        assert_eq!(toks("5F"), vec![Float(5.0)]);
        assert_eq!(toks("5D"), vec![Float(5.0)]);
        assert_eq!(toks("1e5"), vec![Float(100000.0)]);
        assert_eq!(toks("1.5e-3"), vec![Float(0.0015)]);
        assert_eq!(toks("2E+2"), vec![Float(200.0)]);
    }

    #[test]
    fn lex_numeric_literal_errors() {
        assert!(super::tokenize_spanned("0xFFFFFFFFFFFFFFFFF").is_err()); // overflow
        assert!(super::tokenize_spanned("''").is_err()); // empty char
        assert!(super::tokenize_spanned("'ab'").is_err()); // multi-char
        assert!(super::tokenize_spanned("0xZZ").is_ok()); // 0 int + xZZ ident, not an error
    }

    #[test]
    fn lex_high_bit_address_roundtrips() {
        use super::Token::*;
        let toks = |s: &str| {
            super::tokenize_spanned(s)
                .unwrap()
                .into_iter()
                .map(|(t, _)| t)
                .collect::<Vec<_>>()
        };

        // High-bit address (> i64::MAX) lexes to one HexInt whose bits are the address.
        let t = toks("0xffff800012345678");
        assert_eq!(t.len(), 1);
        match t[0] {
            HexInt(x) => assert_eq!(x as u64, 0xffff_8000_1234_5678u64),
            ref other => panic!("expected HexInt, got {other:?}"),
        }

        // u64::MAX round-trips to -1i64 and back.
        let t = toks("0xffffffffffffffff");
        assert_eq!(t.len(), 1);
        match t[0] {
            HexInt(x) => assert_eq!(x as u64, u64::MAX),
            ref other => panic!("expected HexInt, got {other:?}"),
        }

        // Full FROM query with a high-bit address resolves to the exact address.
        assert_eq!(
            super::parse("SELECT * FROM OBJECTS 0xffff800012345678")
                .unwrap()
                .from,
            super::FromSource::Object {
                id: 0xffff_8000_1234_5678,
                is_addr: true
            }
        );

        // A literal beyond u64::MAX still errors.
        assert!(super::tokenize_spanned("999999999999999999999999999").is_err());
    }

    #[test]
    fn numeric_literals_in_arithmetic() {
        assert!(super::parse("SELECT 0xFF + 1 FROM java.lang.String").is_ok());
        assert!(super::parse("SELECT 2 * 1.5D FROM java.lang.String").is_ok());
        assert!(super::parse("SELECT -0144 FROM java.lang.String").is_ok());
    }

    #[test]
    fn ident_star_literal_parses_as_multiplication() {
        // `n*2` must parse as n * 2, not as a glob field named "n*".
        // Previously `n*` was lexed as a single Ident token, causing null.
        let q = super::parse("SELECT n*2 FROM java.lang.String").unwrap();
        match &q.select[0] {
            SelectItem::Expr(e) => match e.as_ref() {
                Expr::Binary {
                    op: ArithOp::Mul,
                    lhs,
                    rhs,
                } => {
                    assert!(
                        matches!(lhs.as_ref(), Expr::Attr(Attr::Field(f)) if f == "n"),
                        "lhs must be field n"
                    );
                    assert!(
                        matches!(rhs.as_ref(), Expr::Lit(Value::Int(2))),
                        "rhs must be Int(2)"
                    );
                }
                other => panic!("expected Binary Mul, got {other:?}"),
            },
            other => panic!("expected Expr SelectItem, got {other:?}"),
        }
    }

    #[test]
    fn parse_at_name_attribute() {
        assert!(super::parse("SELECT @name FROM java.lang.Thread").is_ok());
        assert!(super::parse("SELECT @name FROM java.lang.Thread WHERE @name = \"main\"").is_ok());
    }

    #[test]
    fn parse_at_name_is_refpath_with_tostring_tail() {
        // `@name` expands to RefPath{hops:["name"], tail:ToString} — not DisplayName.
        let q = super::parse("SELECT @name FROM java.lang.Thread").unwrap();
        let items = &q.select;
        assert_eq!(items.len(), 1);
        assert!(
            matches!(
                &items[0],
                crate::query::ast::SelectItem::Attr(crate::query::ast::Attr::RefPath {
                    hops,
                    tail,
                    ..
                }) if hops == &["name"] && matches!(tail.as_ref(), crate::query::ast::Attr::ToString(_))
            ),
            "expected RefPath{{hops:[\"name\"], tail:ToString}}, got {:?}",
            items[0]
        );
    }

    #[test]
    fn parse_and_eval_tohex() {
        assert!(super::parse("SELECT toHex(@objectAddress) FROM java.lang.Thread LIMIT 1").is_ok());
        assert!(super::parse("SELECT toHex(255) FROM java.lang.Thread").is_ok());
    }

    // ============================================================
    // Group D1 — method-call postfix syntax: receiver.name(args)
    // ============================================================

    #[test]
    fn parse_method_postfix() {
        assert!(super::parse("SELECT s.getName() FROM java.lang.Thread s").is_ok());
        assert!(super::parse("SELECT i.intValue() FROM java.lang.Integer i").is_ok());
        assert!(super::parse("SELECT a.get(0) FROM java.util.ArrayList a").is_ok());
        assert!(super::parse("SELECT s.value.@length FROM java.lang.String s").is_ok());
        assert!(super::parse("SELECT i.intValue() * 2 FROM java.lang.Integer i").is_ok());
    }

    #[test]
    fn parse_method_postfix_ast_shape() {
        // s.getName() → Expr::Method { receiver: Attr::Field("s"), name: "getName", args: [] }
        let q = super::parse("SELECT s.getName() FROM java.lang.Thread s").unwrap();
        match &q.select[0] {
            SelectItem::Expr(e) => match e.as_ref() {
                Expr::Method {
                    receiver,
                    name,
                    args,
                } => {
                    assert!(
                        matches!(receiver.as_ref(), Expr::Attr(Attr::Field(f)) if f == "s"),
                        "expected Attr::Field(\"s\"), got {receiver:?}"
                    );
                    assert_eq!(name, "getName");
                    assert!(args.is_empty(), "expected no args, got {args:?}");
                }
                other => panic!("expected Expr::Method, got {other:?}"),
            },
            other => panic!("expected SelectItem::Expr, got {other:?}"),
        }

        // a.get(0) → Expr::Method { receiver: Attr::Field("a"), name: "get", args: [Lit(Int(0))] }
        let q = super::parse("SELECT a.get(0) FROM java.util.ArrayList a").unwrap();
        match &q.select[0] {
            SelectItem::Expr(e) => match e.as_ref() {
                Expr::Method {
                    receiver,
                    name,
                    args,
                } => {
                    assert!(
                        matches!(receiver.as_ref(), Expr::Attr(Attr::Field(f)) if f == "a"),
                        "expected Attr::Field(\"a\"), got {receiver:?}"
                    );
                    assert_eq!(name, "get");
                    assert_eq!(args.len(), 1, "expected 1 arg, got {args:?}");
                    assert!(
                        matches!(&args[0], Expr::Lit(Value::Int(0))),
                        "expected Int(0), got {:?}",
                        args[0]
                    );
                }
                other => panic!("expected Expr::Method, got {other:?}"),
            },
            other => panic!("expected SelectItem::Expr, got {other:?}"),
        }
    }

    #[test]
    fn parse_backing_array_attrs() {
        assert!(super::parse("SELECT @valueArray FROM java.lang.String").is_ok());
        assert!(super::parse("SELECT @referenceArray FROM java.util.ArrayList").is_ok());
    }

    // ============================================================
    // D4b — getKey()/getValue() lower to key/value ref-hops projecting
    // the resolved object's @objectAddress (identity).
    // ============================================================

    #[test]
    fn getkey_lowers_to_key_refpath_objectaddress_tail() {
        // `e.getKey()` normalizes to a one-hop RefPath: hops=["key"] (alias
        // stripped), tail=@objectAddress, projection-only. It must NOT stay an
        // Expr::Method — it rides the RefWalk late-resolution pipeline.
        let q = super::parse("SELECT e.getKey() FROM java.util.HashMap$Node e").unwrap();
        match &q.select[0] {
            SelectItem::Attr(Attr::RefPath { hops, tail, role }) => {
                assert_eq!(hops, &vec!["key".to_string()], "expected single 'key' hop");
                assert_eq!(
                    tail.as_ref(),
                    &Attr::ObjectAddress,
                    "getKey() tail must project the resolved object's address"
                );
                assert_eq!(*role, RefRole::ProjectionOnly);
            }
            other => panic!("expected SelectItem::Attr(RefPath), got {other:?}"),
        }
    }

    #[test]
    fn getvalue_lowers_to_value_refpath_objectaddress_tail() {
        let q = super::parse("SELECT e.getValue() FROM java.util.HashMap$Node e").unwrap();
        match &q.select[0] {
            SelectItem::Attr(Attr::RefPath { hops, tail, .. }) => {
                assert_eq!(hops, &vec!["value".to_string()]);
                assert_eq!(tail.as_ref(), &Attr::ObjectAddress);
            }
            other => panic!("expected SelectItem::Attr(RefPath), got {other:?}"),
        }
    }

    #[test]
    fn non_refhop_methods_are_not_lowered() {
        // getName()/intValue()/size() are scan-time emulated methods (D2/D3) and
        // must remain Expr::Method — they must NOT be lowered to a RefPath.
        for oql in [
            "SELECT s.getName() FROM java.lang.Thread s",
            "SELECT i.intValue() FROM java.lang.Integer i",
            "SELECT c.size() FROM java.util.ArrayList c",
        ] {
            let q = super::parse(oql).unwrap();
            assert!(
                matches!(&q.select[0], SelectItem::Expr(e) if matches!(e.as_ref(), Expr::Method { .. })),
                "method in `{oql}` was unexpectedly lowered away from Expr::Method: {:?}",
                q.select[0]
            );
        }
    }

    #[test]
    fn getkey_with_args_is_not_lowered() {
        // Only ZERO-arg getKey/getValue lower. A getKey(x) (unusual, but guard it)
        // stays an Expr::Method and flows through scan-time dispatch.
        let q = super::parse("SELECT e.getKey(1) FROM java.util.HashMap$Node e").unwrap();
        assert!(
            matches!(&q.select[0], SelectItem::Expr(e) if matches!(e.as_ref(), Expr::Method { .. })),
            "getKey(1) with an arg must not lower: {:?}",
            q.select[0]
        );
    }

    #[test]
    fn parse_gcroot_attrs() {
        assert!(parse("SELECT @GCRoots FROM java.lang.Thread").is_ok());
        assert!(parse("SELECT @GCRootInfo FROM java.lang.Thread").is_ok());
        assert!(parse("SELECT @info FROM java.lang.Thread").is_ok());
        assert!(parse("SELECT @root FROM java.lang.Thread").is_ok());
    }

    #[test]
    fn bare_root_as_where_predicate() {
        // `WHERE @root` desugars to `WHERE @root = true` (not IS NOT NULL).
        // `@root` returns Bool(true/false), never Null, so IS NOT NULL would
        // pass every object; the correct test is equality against true.
        let q = parse("SELECT @objectId FROM java.lang.Thread WHERE @root").unwrap();
        let pred = q.where_.expect("expected WHERE clause");
        match &pred {
            Predicate::Compare { op, rhs, lhs } => {
                assert_eq!(*op, CompareOp::Eq, "expected Eq op, got {op:?}");
                assert_eq!(*lhs, Expr::Attr(Attr::IsGcRoot), "expected IsGcRoot lhs");
                assert_eq!(
                    rhs,
                    &Expr::Lit(Value::Bool(true)),
                    "expected Bool(true) rhs, got {rhs:?}"
                );
            }
            other => panic!("expected Compare predicate, got: {other:?}"),
        }
        // `NOT @root` = objects that are NOT GC roots.
        assert!(parse("SELECT @objectId FROM java.lang.Thread WHERE NOT @root").is_ok());
        // Can be combined with AND/OR.
        assert!(parse(
            "SELECT @objectId FROM INSTANCEOF java.lang.Object WHERE @root AND @retainedHeapSize > 100"
        )
        .is_ok());
    }

    // ============================================================
    // Group: did-you-mean keyword suggestions in parse errors
    // ============================================================

    #[test]
    fn typo_keyword_suggests_correction() {
        let e = parse("SELCT x FROM C").unwrap_err();
        assert!(
            e.0.to_lowercase().contains("did you mean") && e.0.contains("SELECT"),
            "expected a SELECT suggestion, got: {:?}",
            e.0
        );
    }

    #[test]
    fn lev_basic_distances() {
        assert_eq!(lev("SELECT", "SELECT"), 0);
        assert_eq!(lev("SELCT", "SELECT"), 1);
        assert_eq!(lev("FRM", "FROM"), 1);
        assert_eq!(lev("abc", "xyz"), 3);
    }

    #[test]
    fn did_you_mean_finds_near_keyword() {
        assert_eq!(
            did_you_mean("SELCT", KEYWORDS.iter().copied()),
            Some("SELECT".to_string())
        );
        assert_eq!(
            did_you_mean("FRM", KEYWORDS.iter().copied()),
            Some("FROM".to_string())
        );
    }

    #[test]
    fn did_you_mean_ignores_far_tokens() {
        // A real class/identifier that is not close to any keyword must NOT trigger.
        assert_eq!(did_you_mean("java", KEYWORDS.iter().copied()), None);
    }

    #[test]
    fn no_suggestion_when_token_is_valid_identifier_far_from_keywords() {
        // A well-formed query fragment that fails for other reasons must not get a
        // spurious keyword suggestion appended.
        let e = parse("SELECT x FROM").unwrap_err();
        // "FROM" with nothing after -> unexpected end of input; found is None, no suggestion.
        assert!(
            !e.0.contains("did you mean"),
            "no spurious suggestion: {:?}",
            e.0
        );
    }

    // ============================================================
    // Group: GROUP BY and HAVING parsing
    // ============================================================

    #[test]
    fn parse_group_by_simple() {
        let q = super::parse(
            "SELECT @displayName, COUNT(*) FROM java.lang.Thread GROUP BY @displayName",
        )
        .unwrap();
        assert_eq!(q.group_by.len(), 1);
        assert!(matches!(
            &q.group_by[0],
            crate::query::ast::Expr::Attr(crate::query::ast::Attr::DisplayName)
        ));
        assert!(q.having.is_none());
    }

    #[test]
    fn parse_group_by_multi_key() {
        let q = super::parse(
            "SELECT @displayName, @usedHeapSize, COUNT(*) FROM java.lang.Thread \
             GROUP BY @displayName, @usedHeapSize",
        )
        .unwrap();
        assert_eq!(q.group_by.len(), 2);
    }

    #[test]
    fn parse_having() {
        let q = super::parse(
            "SELECT @displayName, COUNT(*) FROM java.lang.Thread \
             GROUP BY @displayName HAVING COUNT(*) > 5",
        )
        .unwrap();
        assert!(q.having.is_some());
    }

    #[test]
    fn parse_having_without_group_by_is_parsed() {
        // Parser accepts HAVING alone — plan_single validates it (Task 3).
        // So this must parse without error; the planner will reject it.
        // (If you prefer to reject in the parser, that's fine too, but then
        //  update the test accordingly and make sure the error message mentions HAVING.)
        // For now: assert it at least doesn't panic.
        let result = super::parse("SELECT COUNT(*) FROM java.lang.Thread HAVING COUNT(*) > 5");
        // Either Ok (parser accepts, planner validates) or Err with "HAVING" in message
        match result {
            Ok(q) => assert!(q.having.is_some()),
            Err(e) => assert!(e.0.to_lowercase().contains("having"), "got: {}", e.0),
        }
    }

    #[test]
    fn group_by_after_where() {
        let q = super::parse(
            "SELECT @displayName, COUNT(*) FROM java.lang.Thread \
             WHERE @usedHeapSize > 100 GROUP BY @displayName",
        )
        .unwrap();
        assert_eq!(q.group_by.len(), 1);
        assert!(q.where_.is_some());
    }

    #[test]
    fn parse_case_when_else() {
        let q = super::parse(
            r#"SELECT CASE WHEN @usedHeapSize > 1000 THEN "large" ELSE "small" END FROM java.lang.String"#,
        )
        .unwrap();
        assert_eq!(q.select.len(), 1);
        let item = &q.select[0];
        assert!(
            matches!(item, crate::query::ast::SelectItem::Expr(e)
                if matches!(e.as_ref(), crate::query::ast::Expr::Case { branches, else_, .. }
                    if branches.len() == 1 && else_.is_some())),
            "expected Case expr, got: {item:?}"
        );
    }

    #[test]
    fn parse_case_when_no_else() {
        let q = super::parse(
            r#"SELECT CASE WHEN @usedHeapSize > 100 THEN "big" END FROM java.lang.String"#,
        )
        .unwrap();
        let item = &q.select[0];
        assert!(
            matches!(item, crate::query::ast::SelectItem::Expr(e)
                if matches!(e.as_ref(), crate::query::ast::Expr::Case { else_, .. } if else_.is_none())),
            "expected Case with no else, got: {item:?}"
        );
    }

    #[test]
    fn parse_case_multi_when() {
        let q = super::parse(
            r#"SELECT CASE WHEN @usedHeapSize > 10000 THEN "xl" WHEN @usedHeapSize > 1000 THEN "lg" ELSE "sm" END FROM java.lang.String"#,
        )
        .unwrap();
        let item = &q.select[0];
        assert!(
            matches!(item, crate::query::ast::SelectItem::Expr(e)
                if matches!(e.as_ref(), crate::query::ast::Expr::Case { branches, .. } if branches.len() == 2)),
            "expected 2 branches, got: {item:?}"
        );
    }

    #[test]
    fn parse_coalesce() {
        let q = super::parse("SELECT COALESCE(@usedHeapSize, 0) FROM java.lang.String").unwrap();
        assert!(
            matches!(&q.select[0], crate::query::ast::SelectItem::Expr(e)
                if matches!(e.as_ref(), crate::query::ast::Expr::Coalesce(args) if args.len() == 2)),
            "got: {:?}",
            q.select[0]
        );
    }

    #[test]
    fn parse_nullif() {
        let q = super::parse("SELECT NULLIF(@usedHeapSize, 0) FROM java.lang.String").unwrap();
        assert!(
            matches!(&q.select[0], crate::query::ast::SelectItem::Expr(e)
                if matches!(e.as_ref(), crate::query::ast::Expr::NullIf { .. })),
            "got: {:?}",
            q.select[0]
        );
    }

    #[test]
    fn same_select_alias_is_rewritten_in_later_expr() {
        use crate::query::ast::{Attr, Expr, SelectItem};
        let q = super::parse(
            "SELECT @retainedHeapSize AS ret, ret - @usedHeapSize AS overhead FROM java.lang.String",
        )
        .unwrap();
        assert_eq!(q.select_aliases[0].as_deref(), Some("ret"));
        assert_eq!(q.select_aliases[1].as_deref(), Some("overhead"));
        let SelectItem::Expr(e) = &q.select[1] else {
            panic!(
                "expected expression in second select item, got: {:?}",
                q.select[1]
            );
        };
        let Expr::Binary { lhs, .. } = e.as_ref() else {
            panic!("expected binary expression, got: {e:?}");
        };
        assert!(
            matches!(lhs.as_ref(), Expr::Attr(Attr::RetainedHeapSize)),
            "expected alias `ret` to rewrite to @retainedHeapSize, got: {lhs:?}"
        );
    }

    #[test]
    fn parse_between() {
        let q =
            super::parse("SELECT * FROM java.lang.String WHERE @usedHeapSize BETWEEN 10 AND 100")
                .unwrap();
        assert!(q.where_.is_some());
        assert!(
            matches!(&q.where_, Some(crate::query::ast::Predicate::And(_, _))),
            "BETWEEN should desugar to And, got: {:?}",
            q.where_
        );
    }

    #[test]
    fn parse_not_between() {
        let q = super::parse(
            "SELECT * FROM java.lang.String WHERE @usedHeapSize NOT BETWEEN 10 AND 100",
        )
        .unwrap();
        assert!(
            matches!(&q.where_, Some(crate::query::ast::Predicate::Or(_, _))),
            "NOT BETWEEN should desugar to Or(Lt, Gt), got: {:?}",
            q.where_
        );
    }

    #[test]
    fn parse_not_between_desugars_to_lt_gt() {
        use crate::query::ast::{CompareOp, Predicate};
        let q = super::parse(
            "SELECT * FROM java.lang.String s WHERE @usedHeapSize NOT BETWEEN 10 AND 100",
        )
        .unwrap();
        // NOT BETWEEN lo AND hi => Or(Lt(subj, lo), Gt(subj, hi))
        if let Some(Predicate::Or(lhs, rhs)) = &q.where_ {
            assert!(
                matches!(
                    lhs.as_ref(),
                    Predicate::Compare {
                        op: CompareOp::Lt,
                        ..
                    }
                ),
                "left branch should be Lt, got: {lhs:?}"
            );
            assert!(
                matches!(
                    rhs.as_ref(),
                    Predicate::Compare {
                        op: CompareOp::Gt,
                        ..
                    }
                ),
                "right branch should be Gt, got: {rhs:?}"
            );
        } else {
            panic!("NOT BETWEEN should produce Or, got: {:?}", q.where_);
        }
    }

    #[test]
    fn coalesce_zero_args_errors() {
        let err = super::parse("SELECT COALESCE() FROM java.lang.String")
            .expect_err("zero-arg COALESCE must error");
        assert!(
            err.0.contains("COALESCE") || err.0.to_lowercase().contains("coalesce"),
            "error must mention COALESCE, got: {}",
            err.0
        );
    }

    #[test]
    fn parse_in_value_list() {
        use crate::query::ast::{CompareOp, Predicate};
        let q = super::parse(
            r#"SELECT * FROM java.lang.String s WHERE toString(s) IN ("MONDAY", "TUESDAY")"#,
        )
        .unwrap();
        // Should desugar to OR chain of = compares
        assert!(
            matches!(&q.where_, Some(Predicate::Or(_, _))),
            "IN list should desugar to OR chain, got: {:?}",
            q.where_
        );
        // Two-element list → exactly one Or node
        if let Some(Predicate::Or(left, right)) = &q.where_ {
            assert!(matches!(
                left.as_ref(),
                Predicate::Compare {
                    op: CompareOp::Eq,
                    ..
                }
            ));
            assert!(matches!(
                right.as_ref(),
                Predicate::Compare {
                    op: CompareOp::Eq,
                    ..
                }
            ));
        }
    }

    #[test]
    fn parse_not_in_value_list() {
        use crate::query::ast::Predicate;
        let q = super::parse(
            r#"SELECT * FROM java.lang.String s WHERE toString(s) NOT IN ("MONDAY", "TUESDAY")"#,
        )
        .unwrap();
        // NOT IN desugars to AND chain of != compares
        assert!(
            matches!(&q.where_, Some(Predicate::And(_, _))),
            "NOT IN list should desugar to AND chain, got: {:?}",
            q.where_
        );
    }

    #[test]
    fn parse_exists() {
        let q = super::parse(
            "SELECT COUNT(*) FROM java.lang.String \
             WHERE EXISTS (SELECT * FROM java.lang.Thread)",
        )
        .unwrap();
        assert!(
            matches!(
                &q.where_,
                Some(crate::query::ast::Predicate::Exists { negated: false, .. })
            ),
            "got: {:?}",
            q.where_
        );
    }

    #[test]
    fn parse_not_exists() {
        let q = super::parse(
            "SELECT COUNT(*) FROM java.lang.String \
             WHERE NOT EXISTS (SELECT * FROM java.lang.Thread)",
        )
        .unwrap();
        assert!(
            matches!(
                &q.where_,
                Some(crate::query::ast::Predicate::Exists { negated: true, .. })
            ),
            "got: {:?}",
            q.where_
        );
    }

    #[test]
    fn parse_is_null_and_is_not_null() {
        use crate::query::ast::{CompareOp, Predicate};
        let q = super::parse("SELECT * FROM java.lang.String s WHERE toString(s) IS NULL").unwrap();
        match &q.where_ {
            Some(Predicate::Compare {
                op: CompareOp::IsNull,
                ..
            }) => {}
            other => panic!("IS NULL should produce IsNull op, got: {other:?}"),
        }
        let q2 =
            super::parse("SELECT * FROM java.lang.String s WHERE toString(s) IS NOT NULL").unwrap();
        match &q2.where_ {
            Some(Predicate::Compare {
                op: CompareOp::IsNotNull,
                ..
            }) => {}
            other => panic!("IS NOT NULL should produce IsNotNull op, got: {other:?}"),
        }
    }

    #[test]
    fn parse_intersect() {
        let q = super::parse(
            "SELECT @displayName FROM java.lang.Thread \
             INTERSECT \
             SELECT @displayName FROM java.lang.String",
        )
        .unwrap();
        assert_eq!(q.intersect_branches.len(), 1);
        assert!(q.except_branches.is_empty());
        assert!(q.union_branches.is_empty());
    }

    #[test]
    fn parse_except() {
        let q = super::parse(
            "SELECT @displayName FROM java.lang.Thread \
             EXCEPT \
             SELECT @displayName FROM java.lang.String",
        )
        .unwrap();
        assert_eq!(q.except_branches.len(), 1);
        assert!(q.intersect_branches.is_empty());
        assert!(q.union_branches.is_empty());
    }

    #[test]
    fn intersect_and_except_mixed_errors() {
        let err = super::parse(
            "SELECT @displayName FROM java.lang.Thread \
             INTERSECT SELECT @displayName FROM java.lang.String \
             EXCEPT SELECT @displayName FROM java.lang.Object",
        )
        .expect_err("mixing INTERSECT and EXCEPT must error");
        assert!(
            err.0.to_lowercase().contains("intersect") || err.0.to_lowercase().contains("except"),
            "error must mention INTERSECT or EXCEPT, got: {}",
            err.0
        );
    }

    #[test]
    fn parse_array_index() {
        let q = super::parse("SELECT s.value[0] FROM java.lang.String s").unwrap();
        let item = &q.select[0];
        assert!(
            matches!(
                item,
                crate::query::ast::SelectItem::Attr(crate::query::ast::Attr::ArrayIndex { .. })
            ),
            "expected ArrayIndex, got: {item:?}"
        );
    }

    #[test]
    fn parse_array_slice() {
        let q = super::parse("SELECT s.value[1:3] FROM java.lang.String s").unwrap();
        let item = &q.select[0];
        assert!(
            matches!(
                item,
                crate::query::ast::SelectItem::Attr(crate::query::ast::Attr::ArraySlice { .. })
            ),
            "expected ArraySlice, got: {item:?}"
        );
    }

    #[test]
    fn parse_array_slice_open_start() {
        let q = super::parse("SELECT s.value[:3] FROM java.lang.String s").unwrap();
        let item = &q.select[0];
        assert!(
            matches!(
                item,
                crate::query::ast::SelectItem::Attr(crate::query::ast::Attr::ArraySlice {
                    start: None,
                    ..
                })
            ),
            "expected open-start slice, got: {item:?}"
        );
    }

    #[test]
    fn parse_array_slice_open_end() {
        let q = super::parse("SELECT s.value[2:] FROM java.lang.String s").unwrap();
        let item = &q.select[0];
        assert!(
            matches!(
                item,
                crate::query::ast::SelectItem::Attr(crate::query::ast::Attr::ArraySlice {
                    end: None,
                    ..
                })
            ),
            "expected open-end slice, got: {item:?}"
        );
    }

    #[test]
    fn parse_error_uses_source_chars_not_debug_names() {
        let err = parse_or_report("[SELCT * FROM java.lang.String").unwrap_err();
        assert!(err.contains('['), "expected '[' in error, got: {err}");
        assert!(
            !err.contains("LBracket"),
            "expected no 'LBracket' in error, got: {err}"
        );
    }

    #[test]
    fn parse_category_attr() {
        let q = parse("SELECT @category FROM java.lang.String").unwrap();
        assert!(
            matches!(
                &q.select[0],
                crate::query::ast::SelectItem::Attr(crate::query::ast::Attr::Category)
            ),
            "expected Category attr, got: {:?}",
            q.select[0]
        );
    }

    #[test]
    fn parse_superclass_attr() {
        let q = parse("SELECT @superclass FROM java.lang.String").unwrap();
        assert!(
            matches!(
                &q.select[0],
                crate::query::ast::SelectItem::Attr(crate::query::ast::Attr::Superclass)
            ),
            "expected Superclass attr, got: {:?}",
            q.select[0]
        );
    }

    #[test]
    fn parse_collection_size_attr() {
        let q = parse("SELECT @collectionSize FROM java.util.ArrayList").unwrap();
        assert!(
            matches!(
                &q.select[0],
                crate::query::ast::SelectItem::Attr(crate::query::ast::Attr::CollectionSize)
            ),
            "expected CollectionSize attr, got: {:?}",
            q.select[0]
        );
    }

    #[test]
    fn parse_fill_ratio_attr() {
        let q = parse("SELECT @fillRatio FROM java.util.HashMap").unwrap();
        assert!(
            matches!(
                &q.select[0],
                crate::query::ast::SelectItem::Attr(crate::query::ast::Attr::FillRatio)
            ),
            "expected FillRatio attr, got: {:?}",
            q.select[0]
        );
    }

    #[test]
    fn parse_value_string_alias_attr() {
        let q = parse("SELECT @valueString FROM java.lang.String").unwrap();
        assert!(
            matches!(
                &q.select[0],
                crate::query::ast::SelectItem::Attr(crate::query::ast::Attr::ToString(s)) if s.is_empty()
            ),
            "expected @valueString to map to ToString(\"\"), got: {:?}",
            q.select[0]
        );
    }

    #[test]
    fn parse_display_string_alias_attr() {
        let q = parse("SELECT @displayString FROM java.lang.String").unwrap();
        assert!(
            matches!(
                &q.select[0],
                crate::query::ast::SelectItem::Attr(crate::query::ast::Attr::ToString(s)) if s.is_empty()
            ),
            "expected @displayString to map to ToString(\"\"), got: {:?}",
            q.select[0]
        );
    }

    #[test]
    fn parse_from_entries() {
        let q = parse("SELECT * FROM ENTRIES java.util.ArrayList").unwrap();
        assert!(
            matches!(
                &q.from,
                crate::query::ast::FromSource::Entries { class }
                    if class == "java.util.ArrayList"
            ),
            "expected FromSource::Entries, got: {:?}",
            q.from
        );
    }

    // Field-string comparison (`t.name = "main"`) must be promoted to a
    // RefPath+ToString so the String reference can be decoded in the late phase.
    #[test]
    fn field_string_compare_promotes_to_refpath() {
        use crate::query::ast::{Attr, CompareOp, Expr, Predicate, Value};
        let q = parse("SELECT * FROM java.lang.Thread t WHERE t.name = \"main\"").unwrap();
        let pred = q.where_.clone().expect("WHERE expected");
        let Predicate::Compare { lhs, op, rhs } = pred else {
            panic!("expected Compare predicate, got {:?}", q.where_);
        };
        assert_eq!(op, CompareOp::Eq);
        // lhs should be RefPath{hops:["name"], tail:ToString}, not Field("name")
        assert!(
            matches!(
                &lhs,
                Expr::Attr(Attr::RefPath { hops, tail, .. })
                    if hops == &["name"]
                    && matches!(tail.as_ref(), Attr::ToString(_))
            ),
            "expected RefPath{{hops:[\"name\"],tail:ToString}} on lhs, got {:?}",
            lhs
        );
        assert!(
            matches!(&rhs, Expr::Lit(Value::Str(s)) if s == "main"),
            "expected Str(\"main\") on rhs, got {:?}",
            rhs
        );
    }

    // LIKE on a field should also be promoted.
    #[test]
    fn field_string_like_promotes_to_refpath() {
        use crate::query::ast::{Attr, CompareOp, Expr, Predicate};
        let q = parse("SELECT * FROM java.lang.Thread t WHERE t.name LIKE \"pool.*\"").unwrap();
        let pred = q.where_.clone().expect("WHERE expected");
        let Predicate::Compare { lhs, op, .. } = pred else {
            panic!("expected Compare predicate");
        };
        assert_eq!(op, CompareOp::Like);
        assert!(
            matches!(
                &lhs,
                Expr::Attr(Attr::RefPath { hops, tail, .. })
                    if hops == &["name"]
                    && matches!(tail.as_ref(), Attr::ToString(_))
            ),
            "expected RefPath on lhs for LIKE, got {:?}",
            lhs
        );
    }

    #[test]
    fn group_by_select_alias_resolves_to_the_select_expression() {
        let q = parse(
            "SELECT s.coder AS c, @usedHeapSize AS sz, COUNT(*) AS n \
             FROM java.lang.String s GROUP BY c, sz",
        )
        .unwrap();
        let by_expr = parse(
            "SELECT s.coder AS c, @usedHeapSize AS sz, COUNT(*) AS n \
             FROM java.lang.String s GROUP BY s.coder, @usedHeapSize",
        )
        .unwrap();
        assert_eq!(q.group_by, by_expr.group_by, "alias must be rewritten");
    }

    #[test]
    fn parse_diagnostics_carry_plain_text_and_position() {
        let ctx = ParseContext::empty();
        let diags = parse_diagnostics("SELECT *\nFROM java.lang.String WHERE )", &ctx).unwrap_err();
        let d = &diags[0];
        assert!(!d.message.is_empty());
        assert_eq!(d.line, Some(2), "error is on the second line: {d:?}");
        assert!(d.column.is_some());
        assert!(
            !d.message.contains('\u{2500}') && !d.message.contains('\u{1b}'),
            "message must be plain text: {}",
            d.message
        );
        assert!(d.rendered.is_some());
        // The CLI rendering is unchanged: still the ariadne text.
        let rendered = parse_or_report("SELECT *\nFROM java.lang.String WHERE )").unwrap_err();
        assert!(rendered.contains("query"), "{rendered}");
    }

    // ── classof(path) and the MAT `classof(x).@name` suffix ──────────────────

    fn first_where_lhs(q: &Query) -> crate::query::ast::Expr {
        match q.where_.as_ref().expect("WHERE") {
            Predicate::Compare { lhs, .. } => lhs.clone(),
            other => panic!("expected Compare, got {other:?}"),
        }
    }

    /// `classof(n.val).@name` used to fail in the tokenizer (no token for the `.`
    /// after `)`); it is the same class-name value as `classof(n.val)`.
    #[test]
    fn classof_path_with_at_name_suffix_parses_as_refpath_classof() {
        for src in [
            r#"SELECT n FROM X n WHERE classof(n.val).@name = "a.B""#,
            r#"SELECT n FROM X n WHERE (classof(n.val).@name = "a.B")"#,
            r#"SELECT n FROM X n WHERE classof(n.val) = "a.B""#,
            r#"SELECT n FROM X n WHERE CLASSOF(n.val).@className = "a.B""#,
        ] {
            let q = parse(src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
            match first_where_lhs(&q) {
                crate::query::ast::Expr::Attr(Attr::RefPath { hops, tail, .. }) => {
                    assert_eq!(hops, vec!["val".to_string()], "{src}");
                    assert!(matches!(*tail, Attr::ClassOf), "{src}");
                }
                other => panic!("{src}: expected RefPath{{val, ClassOf}}, got {other:?}"),
            }
        }
    }

    /// The bare alias form keeps meaning "class of the FROM object", with or
    /// without the `.@name` suffix.
    #[test]
    fn classof_bare_alias_with_and_without_suffix() {
        for src in [
            "SELECT classof(s) FROM java.lang.String s",
            "SELECT classof(s).@name FROM java.lang.String s",
        ] {
            let q = parse(src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
            assert_eq!(q.select, vec![attr_sel(Attr::ClassOf)], "{src}");
        }
    }

    /// Deeper paths keep every hop below the alias.
    #[test]
    fn classof_deep_path_keeps_all_hops() {
        let q = parse("SELECT classof(n.val.cache.store).@name FROM X n").unwrap();
        match &q.select[..] {
            [SelectItem::Attr(Attr::RefPath { hops, tail, .. })] => {
                assert_eq!(hops, &["val", "cache", "store"]);
                assert!(matches!(**tail, Attr::ClassOf));
            }
            other => panic!("{other:?}"),
        }
    }

    // ── SQL-style spellings: `<>`, parenthesised set-operation branches ──────

    #[test]
    fn angle_bracket_not_equal_is_ne() {
        let q = parse("SELECT s FROM java.lang.String s WHERE s.hash <> 0").unwrap();
        match q.where_ {
            Some(Predicate::Compare { op, .. }) => assert_eq!(op, CompareOp::Ne),
            other => panic!("{other:?}"),
        }
        // `<` and `<=` are unaffected
        assert!(parse("SELECT s FROM java.lang.String s WHERE s.hash < 1").is_ok());
        assert!(parse("SELECT s FROM java.lang.String s WHERE s.hash <= 1").is_ok());
    }

    #[test]
    fn parenthesised_head_and_set_branches_parse() {
        for src in [
            "(SELECT a FROM A a) UNION (SELECT b FROM B b)",
            "(SELECT a FROM A a) UNION ALL (SELECT b FROM B b) ORDER BY a",
            "(SELECT a FROM A a) UNION (SELECT b FROM B b) ORDER BY a DESC LIMIT 5 OFFSET 2",
            "SELECT a FROM A a INTERSECT (SELECT b FROM B b)",
            "(SELECT a FROM A a) EXCEPT (SELECT b FROM B b)",
        ] {
            let q = parse(src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
            let branches =
                q.union_branches.len() + q.intersect_branches.len() + q.except_branches.len();
            assert_eq!(branches, 1, "{src}");
        }
        let q =
            parse("(SELECT a FROM A a) UNION (SELECT b FROM B b) ORDER BY a DESC LIMIT 5 OFFSET 2")
                .unwrap();
        // The ORDER BY after the last branch orders the whole union result.
        assert!(q.union_order_by.is_some() && q.order_by.is_none());
        assert_eq!(q.union_limit, Some(5));
        assert_eq!(q.offset, Some(2));
    }

    #[test]
    fn tostring_of_an_unqualified_field_names_the_field() {
        let q = super::parse("SELECT toString(name) AS t FROM app.Item i").unwrap();
        assert!(
            matches!(
                &q.select[0],
                SelectItem::Attr(Attr::RefPath { hops, tail, .. })
                    if hops == &["name"] && matches!(tail.as_ref(), Attr::ToString(_))
            ),
            "got {:?}",
            q.select[0]
        );
    }

    #[test]
    fn tostring_of_the_alias_stays_the_object() {
        let q = super::parse("SELECT toString(i) AS t FROM app.Item i").unwrap();
        assert!(matches!(&q.select[0], SelectItem::ToString(a) if a == "i"));
    }

    #[test]
    fn having_text_compare_keeps_the_column_reference() {
        // HAVING names output columns: `c = "x"` must not become a decoded-String path.
        let q = super::parse(
            "SELECT classof(i) AS c, COUNT(*) AS n FROM app.Item i GROUP BY classof(i) \
             HAVING c = \"app.Item\"",
        )
        .unwrap();
        let Some(Predicate::Compare { lhs, .. }) = &q.having else {
            panic!("expected a comparison");
        };
        assert!(
            matches!(lhs, Expr::Attr(Attr::Field(f)) if f == "c"),
            "got {lhs:?}"
        );
    }

    #[test]
    fn cte_is_visible_inside_in_and_exists_subqueries() {
        let q = super::parse(
            "WITH big AS (SELECT i.qty AS q FROM app.Item i WHERE i.qty > 5) \
             SELECT COUNT(*) FROM app.Item i WHERE i.qty IN (SELECT b.q FROM big b) \
             AND EXISTS (SELECT b.q FROM big b)",
        )
        .unwrap();
        fn subqueries(p: &Predicate, out: &mut Vec<Query>) {
            match p {
                Predicate::And(a, b) | Predicate::Or(a, b) => {
                    subqueries(a, out);
                    subqueries(b, out);
                }
                Predicate::InSubquery { inner, .. } | Predicate::Exists { inner, .. } => {
                    out.push((**inner).clone())
                }
                _ => {}
            }
        }
        let mut inners = Vec::new();
        subqueries(q.where_.as_ref().unwrap(), &mut inners);
        assert_eq!(inners.len(), 2);
        for inner in inners {
            assert!(
                inner.from.as_subquery().is_some(),
                "the CTE name must become a FROM subquery, got {:?}",
                inner.from
            );
        }
    }
}
