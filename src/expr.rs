//! Safe evaluation of constant expressions found in block `Value` properties
//! (`zeros(30,1)`, `ones(30,1)*90*pi/180`, `eye(3)`, matrix literals).
//!
//! Produces human-readable descriptions, never executes anything — this is a
//! deliberately tiny evaluator covering the shapes Simulink exports actually
//! contain. Anything outside the grammar returns `None` and callers keep the
//! raw expression (honest fallback, no fabricated evaluation).

/// A parsed constant value, described in agent-readable terms.
#[derive(Debug, Clone, PartialEq)]
enum Const {
    Scalar(f64),
    Bool(bool),
    /// `zeros`/`ones`/`nan`-style fill, optionally scaled: rows × cols of `fill`.
    Fill {
        rows: u32,
        cols: u32,
        fill: f64,
    },
    Identity(u32),
    /// `[a b; c d]` literal: row count, col count, element count (values not
    /// tracked — description carries the raw matrix for small ones).
    Literal {
        rows: u32,
        cols: u32,
        elems: u32,
    },
    Str(String),
}

/// Evaluate a constant expression into a short description, e.g.
/// `ones(30,1)*90*pi/180` → `"30x1 matrix of 471.2389"`.
/// Returns `None` for anything outside the safe grammar.
pub fn describe_const_expr(expr: &str) -> Option<String> {
    let mut p = Parser {
        b: expr.as_bytes(),
        i: 0,
    };
    let c = p.expr()?;
    p.ws();
    if p.i != p.b.len() {
        return None;
    }
    Some(describe(&c, expr))
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && (self.b[self.i] as char).is_whitespace() {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn ident(&mut self) -> Option<String> {
        self.ws();
        let s = self.i;
        while self.i < self.b.len() && (self.b[self.i] as char).is_ascii_alphanumeric()
            || self.peek() == Some(b'_')
        {
            self.i += 1;
        }
        (self.i > s).then(|| String::from_utf8_lossy(&self.b[s..self.i]).into_owned())
    }
    fn number(&mut self) -> Option<f64> {
        self.ws();
        let s = self.i;
        while self.i < self.b.len() && matches!(self.b[self.i], b'0'..=b'9' | b'.' | b'e' | b'E') {
            self.i += 1;
        }
        if matches!(self.peek(), Some(b'+') | Some(b'-'))
            && self.i > s
            && matches!(self.b[self.i - 1], b'e' | b'E')
        {
            self.i += 1;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
        }
        std::str::from_utf8(&self.b[s..self.i]).ok()?.parse().ok()
    }

    /// expr := term (('+'|'-') term)*
    fn expr(&mut self) -> Option<Const> {
        let mut l = self.term()?;
        loop {
            if self.eat(b'+') {
                l = add(&l, &self.term()?)?;
            } else if self.eat(b'-') {
                l = add(&l, &neg(&self.term()?)?)?;
            } else {
                return Some(l);
            }
        }
    }
    /// term := factor (('*'|'/'|'.*'|'./') factor)*
    fn term(&mut self) -> Option<Const> {
        let mut l = self.factor()?;
        loop {
            self.ws();
            // element-wise `.*`/`./` evaluate identically for scalars/fills.
            if self.peek() == Some(b'.')
                && matches!(self.b.get(self.i + 1), Some(b'*') | Some(b'/'))
            {
                self.i += 1;
            }
            if self.eat(b'*') {
                l = mul(&l, &self.factor()?)?;
            } else if self.eat(b'/') {
                l = mul(&l, &recip(&self.factor()?)?)?;
            } else {
                return Some(l);
            }
        }
    }
    /// factor := '-' factor | '(' expr ')' | ident ('(' args ')')? | number | '[' literal ']' | '\'' str '\''
    fn factor(&mut self) -> Option<Const> {
        self.ws();
        if self.eat(b'-') {
            return neg(&self.factor()?);
        }
        if self.eat(b'+') {
            return self.factor();
        }
        if self.eat(b'(') {
            let c = self.expr()?;
            return self.eat(b')').then_some(c);
        }
        if self.eat(b'[') {
            return self.matrix();
        }
        if self.eat(b'\'') {
            let s = self.i;
            while self.i < self.b.len() && self.b[self.i] != b'\'' {
                self.i += 1;
            }
            let v = String::from_utf8_lossy(&self.b[s..self.i]).into_owned();
            return self.eat(b'\'').then_some(Const::Str(v));
        }
        match self.peek()? {
            c if c.is_ascii_digit() || c == b'.' => self.number().map(Const::Scalar),
            c if c.is_ascii_alphabetic() => {
                let id = self.ident()?;
                if self.eat(b'(') {
                    let mut args = Vec::new();
                    if !self.eat(b')') {
                        loop {
                            args.push(self.expr()?);
                            if self.eat(b')') {
                                break;
                            }
                            if !self.eat(b',') {
                                return None;
                            }
                        }
                    }
                    self.func(&id, &args)
                } else {
                    match id.as_str() {
                        "pi" => Some(Const::Scalar(std::f64::consts::PI)),
                        "true" => Some(Const::Bool(true)),
                        "false" => Some(Const::Bool(false)),
                        "nan" | "NaN" => Some(Const::Scalar(f64::NAN)),
                        "inf" | "Inf" => Some(Const::Scalar(f64::INFINITY)),
                        _ => None, // bare identifiers are workspace symbols — not evaluable
                    }
                }
            }
            _ => None,
        }
    }
    /// `[ ... ]` — rows separated by `;` or newline, cols by space/comma.
    /// Only counts shape (honest: values aren't tracked beyond scalars).
    fn matrix(&mut self) -> Option<Const> {
        let (mut seps, mut cols, mut elems) = (0u32, 0u32, 0u32);
        loop {
            self.ws();
            if self.eat(b']') {
                return Some(Const::Literal {
                    rows: seps + 1,
                    cols,
                    elems,
                });
            }
            // every element must itself be a safe scalar-ish expr
            self.expr()?;
            elems += 1;
            if seps == 0 {
                cols += 1;
            }
            self.ws();
            match self.peek()? {
                b';' | b'\n' => {
                    self.i += 1;
                    seps += 1;
                }
                b',' => {
                    self.i += 1;
                }
                b']' => {}
                // whitespace alone separates columns inside a row
                _ => {}
            }
        }
    }
    fn func(&mut self, name: &str, args: &[Const]) -> Option<Const> {
        let dims = |a: &[Const]| -> Option<(u32, u32)> {
            let d = |c: &Const| match c {
                Const::Scalar(f) if f.fract() == 0.0 && *f > 0.0 => Some(*f as u32),
                _ => None,
            };
            match a {
                [n] => d(n).map(|n| (n, n)),
                [n, m] => Some((d(n)?, d(m)?)),
                _ => None,
            }
        };
        match name {
            "zeros" => Some(match dims(args)? {
                (1, 1) => Const::Scalar(0.0),
                (r, c) => Const::Fill {
                    rows: r,
                    cols: c,
                    fill: 0.0,
                },
            }),
            "ones" => Some(match dims(args)? {
                (1, 1) => Const::Scalar(1.0),
                (r, c) => Const::Fill {
                    rows: r,
                    cols: c,
                    fill: 1.0,
                },
            }),
            "eye" => Some(match dims(args)? {
                (1, 1) => Const::Scalar(1.0),
                (r, c) if r == c => Const::Identity(r),
                _ => return None,
            }),
            "nan" | "NaN" => {
                let (r, c) = dims(args)?;
                Some(Const::Fill {
                    rows: r,
                    cols: c,
                    fill: f64::NAN,
                })
            }
            "inf" | "Inf" => {
                let (r, c) = dims(args)?;
                Some(Const::Fill {
                    rows: r,
                    cols: c,
                    fill: f64::INFINITY,
                })
            }
            "sqrt" | "abs" | "exp" | "log" | "sin" | "cos" | "tan" | "floor" | "ceil" | "round" => {
                let f = |v: &Const| -> Option<f64> {
                    match v {
                        Const::Scalar(x) => Some(*x),
                        _ => None,
                    }
                };
                let x = f(args.first()?)?;
                let v = match name {
                    "sqrt" => x.sqrt(),
                    "abs" => x.abs(),
                    "exp" => x.exp(),
                    "log" => x.ln(),
                    "sin" => x.sin(),
                    "cos" => x.cos(),
                    "tan" => x.tan(),
                    "floor" => x.floor(),
                    "ceil" => x.ceil(),
                    _ => x.round(),
                };
                Some(Const::Scalar(v))
            }
            _ => None,
        }
    }
}

fn neg(c: &Const) -> Option<Const> {
    Some(match c {
        Const::Scalar(f) => Const::Scalar(-f),
        Const::Fill { rows, cols, fill } => Const::Fill {
            rows: *rows,
            cols: *cols,
            fill: -*fill,
        },
        _ => return None,
    })
}
fn recip(c: &Const) -> Option<Const> {
    match c {
        Const::Scalar(f) if *f != 0.0 => Some(Const::Scalar(1.0 / f)),
        _ => None,
    }
}
fn add(a: &Const, b: &Const) -> Option<Const> {
    match (a, b) {
        (Const::Scalar(x), Const::Scalar(y)) => Some(Const::Scalar(x + y)),
        (
            Const::Fill {
                rows: r1,
                cols: c1,
                fill: f1,
            },
            Const::Fill {
                rows: r2,
                cols: c2,
                fill: f2,
            },
        ) if r1 == r2 && c1 == c2 => Some(Const::Fill {
            rows: *r1,
            cols: *c1,
            fill: f1 + f2,
        }),
        _ => None,
    }
}
fn mul(a: &Const, b: &Const) -> Option<Const> {
    match (a, b) {
        (Const::Scalar(x), Const::Scalar(y)) => Some(Const::Scalar(x * y)),
        (Const::Fill { rows, cols, fill }, Const::Scalar(k))
        | (Const::Scalar(k), Const::Fill { rows, cols, fill }) => Some(Const::Fill {
            rows: *rows,
            cols: *cols,
            fill: fill * k,
        }),
        _ => None, // matrix×matrix, identity scaling etc. — out of scope, stay honest
    }
}

fn describe(c: &Const, raw: &str) -> String {
    let num = |f: f64| {
        if f.fract() == 0.0 && f.abs() < 1e15 {
            format!("{}", f as i64)
        } else {
            format!("{f:.6}")
        }
    };
    match c {
        Const::Scalar(f) => num(*f),
        Const::Bool(b) => b.to_string(),
        Const::Identity(n) => format!("{n}x{n} identity matrix"),
        Const::Fill { rows, cols, fill } => {
            if *cols == 1 {
                format!("{rows}-element vector of {}", num(*fill))
            } else {
                format!("{rows}x{cols} matrix of {}", num(*fill))
            }
        }
        Const::Literal { rows, cols, elems } => {
            if *elems <= 12 {
                format!("{rows}x{cols} matrix {raw}")
            } else {
                format!("{rows}x{cols} matrix literal ({elems} elements)")
            }
        }
        Const::Str(s) => format!("\"{s}\""),
    }
}

#[cfg(test)]
mod tests {
    use super::describe_const_expr as d;

    #[test]
    fn scalars_and_arithmetic() {
        assert_eq!(d("42"), Some("42".into()));
        assert_eq!(d("0.5"), Some("0.500000".into()));
        assert_eq!(d("1.5*2"), Some("3".into()));
        assert_eq!(d("90*pi/180"), Some("1.570796".into()));
        assert_eq!(d("-(2+3)"), Some("-5".into()));
        assert_eq!(d("sqrt(4)"), Some("2".into()));
    }

    #[test]
    fn generators() {
        assert_eq!(d("eye(3)"), Some("3x3 identity matrix".into()));
        assert_eq!(d("zeros(3, 1)"), Some("3-element vector of 0".into()));
        assert_eq!(
            d("ones(30,1)*90*pi/180"),
            Some("30-element vector of 1.570796".into())
        );
        assert_eq!(d("zeros(30,1)"), Some("30-element vector of 0".into()));
        assert_eq!(d("ones(2,3)"), Some("2x3 matrix of 1".into()));
    }

    #[test]
    fn literals_and_strings() {
        assert_eq!(d("[1 2 3]"), Some("1x3 matrix [1 2 3]".into()));
        assert_eq!(d("[1 0; 0 1]"), Some("2x2 matrix [1 0; 0 1]".into()));
        assert_eq!(d("'armature'"), Some("\"armature\"".into()));
    }

    #[test]
    fn honest_unknowns() {
        assert_eq!(d("some_workspace_var"), None);
        assert_eq!(d("ROBOT_DEF.links"), None);
        assert_eq!(d("eye(3)*ones(3,3)"), None);
        assert_eq!(d("f(x)"), None);
        assert_eq!(d("1+"), None);
    }
}
