//! `${service.KEY}` and `${project.service.KEY}` in env values. Only text in and text out: nothing here reads the database or
//! knows who asks. A service of another project is in a scope as `project.service`; what it references itself is read in its
//! own project.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use temuku_proto::deploy::check;

/// The name under which the variables of the project itself are referenced.
pub const SHARED: &str = "shared";
const MAX_DEPTH: usize = 10;
/// Of everything that is looked up for one service. A few values that use each other many times would grow without end.
const MAX_BYTES: usize = 2 * 1024 * 1024;

/// What a service lets others use.
#[derive(Default)]
pub struct Vars {
    pub env: BTreeMap<String, String>,
    /// HOST, PORT and DOMAIN of an app, and what a database that Temuku runs offers, which references its own env.
    /// An env value of the same name wins.
    pub offers: BTreeMap<String, String>,
}

/// The services of one project and `shared` by name, and those of shared projects as `project.service`.
pub type Scope = BTreeMap<String, Vars>;

/// Why a value cannot be made. Holds names only.
#[derive(Debug, PartialEq)]
pub struct Broken {
    pub reference: String,
    pub why: &'static str,
}

enum Token<'a> {
    Text(&'a str),
    Ref { service: &'a str, key: &'a str },
}

/// The text in pieces, each with how it was written.
fn tokens(text: &str) -> Vec<(&str, Token<'_>)> {
    let mut found = Vec::new();
    let (mut start, mut at) = (0, 0);
    while let Some(next) = text[at..].find('$').map(|i| at + i) {
        let rest = &text[next..];
        let piece = if rest.starts_with("$${") {
            Some((3, Token::Text("${")))
        } else {
            reference(rest).map(|(length, service, key)| (length, Token::Ref { service, key }))
        };
        let Some((length, token)) = piece else {
            at = next + 1;
            continue;
        };
        if start < next {
            found.push((&text[start..next], Token::Text(&text[start..next])));
        }
        found.push((&rest[..length], token));
        (start, at) = (next + length, next + length);
    }
    if start < text.len() {
        found.push((&text[start..], Token::Text(&text[start..])));
    }
    found
}

/// A reference at the start of the text: its length, service and key. The service is `project.service` for one of another
/// project; names hold no dot, so that is never unclear. `${HOME}` is none.
fn reference(text: &str) -> Option<(usize, &str, &str)> {
    // Longer than any name and key: an open brace must not make a long text slow to read.
    let end = text.bytes().take(200).position(|b| b == b'}')?;
    let (service, key) = text[..end].strip_prefix("${")?.rsplit_once('.')?;
    let named = service.split_once('.').map_or_else(|| check::name(service), |(project, name)| check::name(project) && check::name(name));
    (named && check::env_key(key)).then_some((end + 1, service, key))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Used {
    pub key: String,
    pub service: String,
    pub target: String,
    /// The value is this reference and nothing else.
    pub alone: bool,
}

/// The references in a set of variables, each once per variable.
pub fn used(env: &BTreeMap<String, String>) -> Vec<Used> {
    let mut all: Vec<Used> = Vec::new();
    for (name, text) in env {
        let tokens = tokens(text);
        let from = all.len();
        for (_, token) in &tokens {
            let Token::Ref { service, key } = token else { continue };
            if !all[from..].iter().any(|u| u.service == *service && u.target == *key) {
                all.push(Used { key: name.clone(), service: (*service).into(), target: (*key).into(), alone: tokens.len() == 1 });
            }
        }
    }
    all
}

/// The text when it is exactly one reference, so that it holds no secret.
pub fn alone(text: &str) -> Option<&str> {
    matches!(tokens(text)[..], [(_, Token::Ref { .. })]).then_some(text)
}

/// Whether the text is references and nothing between them, so that it holds no secret.
pub fn only(text: &str) -> bool {
    !text.is_empty() && tokens(text).iter().all(|(_, token)| matches!(token, Token::Ref { .. }))
}

/// The same text with other names of services, where `new` gives one for a service as it is written.
pub fn rename(text: &str, new: impl Fn(&str) -> Option<String>) -> String {
    let renamed = |(raw, token): (&str, Token)| match token {
        Token::Ref { service, key } => new(service).map_or_else(|| raw.into(), |to| format!("${{{to}.{key}}}")),
        Token::Text(_) => raw.into(),
    };
    tokens(text).into_iter().map(renamed).collect()
}

/// The env of one service with every reference replaced, or why that is not possible, for each variable.
pub fn resolve(scope: &Scope, service: &str) -> BTreeMap<String, Result<String, Broken>> {
    walk(scope, service).0
}

/// Every `service.KEY` that the env of a service asks for, also further down and also when it is broken there.
pub fn reached(scope: &Scope, service: &str) -> BTreeSet<(String, String)> {
    walk(scope, service).1.reached.into_iter().map(|(s, k)| (s.to_owned(), k.to_owned())).collect()
}

/// The values of other services that went into the env of this one, by reference like `db.PASSWORD`. Each is a secret of its own.
pub fn borrowed(scope: &Scope, service: &str) -> BTreeMap<String, String> {
    let known = walk(scope, service).1.known;
    let of_env = |other: &str, key: &str| other != service && scope[other].env.contains_key(key);
    known.into_iter().filter(|((other, key), _)| of_env(other, key)).map(|((other, key), (text, _))| (format!("{other}.{key}"), text)).collect()
}

type Known<'a> = HashMap<(&'a str, &'a str), (String, usize)>;

fn walk<'a>(scope: &'a Scope, service: &str) -> (BTreeMap<String, Result<String, Broken>>, Walk<'a>) {
    let mut walk = Walk { scope, known: HashMap::new(), reached: BTreeSet::new(), path: Vec::new(), bytes: 0 };
    let Some((service, vars)) = scope.get_key_value(service) else { return (BTreeMap::new(), walk) };
    let mut all = BTreeMap::new();
    for key in vars.env.keys() {
        // What the variable before left behind when it was broken.
        walk.path.clear();
        all.insert(key.clone(), walk.value(service, key).map(|(text, _)| text));
    }
    (all, walk)
}

struct Walk<'a> {
    scope: &'a Scope,
    /// Values that are done, and how deep their own references go.
    known: Known<'a>,
    reached: BTreeSet<(&'a str, &'a str)>,
    path: Vec<(&'a str, &'a str)>,
    bytes: usize,
}

impl<'a> Walk<'a> {
    fn value(&mut self, service: &'a str, key: &'a str) -> Result<(String, usize), Broken> {
        self.reached.insert((service, key));
        let broken = |why| Err(Broken { reference: format!("${{{service}.{key}}}"), why });
        let missing = if service.contains('.') { "names no service of a shared project on this server" } else { "names a service that does not exist" };
        if self.path.contains(&(service, key)) {
            return broken("leads back to itself");
        }
        if let Some((text, below)) = self.known.get(&(service, key)) {
            if self.path.len() + below > MAX_DEPTH {
                return broken("goes more than 10 references deep");
            }
            return Ok((text.clone(), *below));
        }
        if self.path.len() > MAX_DEPTH {
            return broken("goes more than 10 references deep");
        }
        let Some(vars) = self.scope.get(service) else { return broken(missing) };
        // In a service of another project, `${db.KEY}` and `${shared.KEY}` mean those of that project.
        let project = service.split_once('.').map(|(project, _)| project);
        let (mut text, mut below) = (String::new(), 0);
        if let Some(raw) = vars.env.get(key).or_else(|| vars.offers.get(key)) {
            self.path.push((service, key));
            for (_, token) in tokens(raw) {
                match token {
                    Token::Text(plain) => text += plain,
                    Token::Ref { service, key } => {
                        let service = match project.filter(|_| !service.contains('.')) {
                            None => service,
                            Some(project) => {
                                let name = format!("{project}.{service}");
                                match self.scope.get_key_value(name.as_str()) {
                                    Some((name, _)) => name.as_str(),
                                    None => return Err(Broken { reference: format!("${{{name}.{key}}}"), why: "names a service that does not exist" }),
                                }
                            }
                        };
                        let (value, deep) = self.value(service, key)?;
                        text += &value;
                        below = below.max(deep + 1);
                    }
                }
                if self.bytes + text.len() > MAX_BYTES {
                    return broken("makes the variables too large");
                }
            }
            self.path.pop();
        } else {
            return broken("names a variable that does not exist");
        }
        self.bytes += text.len();
        self.known.insert((service, key), (text.clone(), below));
        Ok((text, below))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(services: &[(&str, &[(&str, &str)])]) -> Scope {
        let vars = |env: &[(&str, &str)]| env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        services.iter().map(|(name, env)| (name.to_string(), Vars { env: vars(env), offers: vars(&[("HOST", "p-host"), ("PORT", "80")]) })).collect()
    }

    fn one(scope: &Scope, key: &str) -> Result<String, Broken> {
        resolve(scope, "web").remove(key).unwrap()
    }

    #[test]
    fn reached_names_every_variable_asked_for_also_further_down_and_broken() {
        let all = scope(&[("web", &[("A", "${infra.db.URL}"), ("B", "${gone.X}")]), ("infra.db", &[("URL", "${db.USER}:${shared.Y}")]), ("infra.shared", &[])]);
        let found: Vec<String> = reached(&all, "web").into_iter().map(|(s, k)| format!("{s}.{k}")).collect();
        assert_eq!(found, ["gone.X", "infra.db.URL", "infra.db.USER", "web.A", "web.B"], "a value stops at its first broken reference");
        assert!(reached(&all, "nobody").is_empty());
    }

    fn broken(reference: &str, why: &'static str) -> Result<String, Broken> {
        Err(Broken { reference: reference.into(), why })
    }

    #[test]
    fn text_around_references() {
        let s = scope(&[
            ("web", &[
                ("ALONE", "${db.URL}"),
                ("MIXED", "pre ${db.USER}:${db.PASS}@${db.HOST}:${db.PORT}/x${shared.ENV}"),
                ("PLAIN", "${HOME} $5 $HOME ${ db.URL } ${DB.URL} ${db.} ${.URL} ${db.URL ${a.b.c.D} ${A.b.C} ${a..C} ${.b.C} $"),
                ("ESCAPED", "$${db.URL} $$${db.URL} $${HOME}"),
                ("UNICODE", "é$é${db.USER}é"),
                ("EMPTY", ""),
            ]),
            ("db", &[("URL", "postgres://x"), ("USER", "u"), ("PASS", "p"), ("PORT", "5432")]),
            ("shared", &[("ENV", "live")]),
        ]);
        assert_eq!(one(&s, "ALONE").unwrap(), "postgres://x");
        assert_eq!(one(&s, "MIXED").unwrap(), "pre u:p@p-host:5432/xlive", "an env value wins over a built-in name");
        assert_eq!(one(&s, "PLAIN").unwrap(), "${HOME} $5 $HOME ${ db.URL } ${DB.URL} ${db.} ${.URL} ${db.URL ${a.b.c.D} ${A.b.C} ${a..C} ${.b.C} $");
        assert_eq!(one(&s, "ESCAPED").unwrap(), "${db.URL} $${db.URL} ${HOME}");
        assert_eq!(one(&s, "UNICODE").unwrap(), "é$éué");
        assert_eq!(one(&s, "EMPTY").unwrap(), "");
        assert!(!resolve(&s, "web").contains_key("HOST"), "built-in names do not go into the container");
        assert!(resolve(&s, "nobody").is_empty());
    }

    #[test]
    fn what_was_inserted_is_never_read_again() {
        let s = scope(&[
            ("web", &[("A", "${db.TRICK}"), ("B", "${db.HALF}{db.SECRET}"), ("C", "$${db.SECRET}")]),
            ("db", &[("TRICK", "$${db.SECRET}"), ("HALF", "$"), ("SECRET", "s3cret")]),
        ]);
        for key in ["A", "B", "C"] {
            assert_eq!(one(&s, key).unwrap(), "${db.SECRET}", "{key}");
        }
    }

    #[test]
    fn missing_things_and_circles() {
        let s = scope(&[
            ("web", &[
                ("SERVICE", "x${gone.URL}"),
                ("KEY", "${db.GONE}"),
                ("FAR", "${db.FAR}"),
                ("SELF", "${web.SELF}"),
                ("CIRCLE", "${db.CIRCLE}"),
                ("FINE", "${web.PLAIN}"),
                ("PLAIN", "1"),
            ]),
            ("db", &[("FAR", "${gone.URL}"), ("CIRCLE", "${web.CIRCLE}")]),
        ]);
        assert_eq!(one(&s, "SERVICE"), broken("${gone.URL}", "names a service that does not exist"));
        assert_eq!(one(&s, "KEY"), broken("${db.GONE}", "names a variable that does not exist"));
        assert_eq!(one(&s, "FAR"), broken("${gone.URL}", "names a service that does not exist"));
        assert_eq!(one(&s, "SELF"), broken("${web.SELF}", "leads back to itself"));
        assert_eq!(one(&s, "CIRCLE"), broken("${web.CIRCLE}", "leads back to itself"));
        assert_eq!(one(&s, "FINE").unwrap(), "1", "one broken variable does not break the others");
    }

    #[test]
    fn at_most_ten_deep() {
        // V0 is plain, V1 uses it, and so on. Small names come first, so later ones meet values that are known.
        for names in [["V%", "W%"], ["V%", "A%"]] {
            let env: Vec<(String, String)> = (0..=11)
                .map(|n| (names[0].replace('%', &format!("{n:02}")), if n == 0 { "end".into() } else { format!("${{web.V{:02}}}", n - 1) }))
                .chain([(names[1].replace('%', "10"), "${web.V09}".into()), (names[1].replace('%', "11"), "${web.V10}".into())])
                .collect();
            let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let all = resolve(&scope(&[("web", &env)]), "web");
            assert_eq!(all["V10"].as_ref().unwrap(), "end");
            assert_eq!(all[&names[1].replace('%', "10")].as_ref().unwrap(), "end");
            for deep in ["V11", &names[1].replace('%', "11")] {
                assert_eq!(all[deep].as_ref().unwrap_err().why, "goes more than 10 references deep", "{deep}");
            }
        }
    }

    #[test]
    fn values_that_double_stay_small() {
        let twice = |n: usize| format!("${{web.V{n}}}").repeat(1000);
        let env: Vec<(String, String)> = (0..=9).map(|n| (format!("V{n}"), if n == 0 { "x".repeat(1000) } else { twice(n - 1) })).collect();
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let all = resolve(&scope(&[("web", &env)]), "web");
        assert!(all["V1"].is_ok());
        assert_eq!(all["V9"].as_ref().unwrap_err().why, "makes the variables too large");
    }

    #[test]
    fn names_of_references() {
        let env = BTreeMap::from([("A".to_string(), "${db.URL}".to_string()), ("B".into(), "x${db.URL}${db.URL}${shared.K}".into()), ("C".into(), "$${db.URL}".into())]);
        let found: Vec<_> = used(&env).iter().map(|u| (u.key.clone(), format!("{}.{}", u.service, u.target), u.alone)).collect();
        assert_eq!(found, [("A".into(), "db.URL".into(), true), ("B".into(), "db.URL".into(), false), ("B".into(), "shared.K".into(), false)]);
        assert_eq!((alone("${db.URL}"), alone(" ${db.URL}"), alone("$${db.URL}"), alone("secret")), (Some("${db.URL}"), None, None, None));
        let known = ["${db.URL}", "${db.URL}${infra.pg.KEY}", "", "${db.URL} ", "a${db.URL}", "$${db.URL}", "${HOME}", "secret"];
        assert_eq!(known.map(only), [true, true, false, false, false, false, false, false]);
        let pg = |service: &str| (service == "db").then(|| "pg".to_string());
        assert_eq!(rename("$${db.A} ${db.A}${dbx.A} ${HOME} ${db.B} ${x.db.C}", pg), "$${db.A} ${pg.A}${dbx.A} ${HOME} ${pg.B} ${x.db.C}");
        let env = BTreeMap::from([("A".to_string(), "${infra.pg.URL}${shared.K}".to_string())]);
        assert_eq!(used(&env).iter().map(|u| u.service.as_str()).collect::<Vec<_>>(), ["infra.pg", "shared"]);
    }

    #[test]
    fn services_of_a_shared_project() {
        let s = scope(&[
            ("web", &[
                ("URL", "${infra.pg.URL}"),
                ("NONE", "${other.pg.URL}"),
                ("INSIDE", "${infra.pg.FAR}"),
                ("CIRCLE", "${infra.pg.CIRCLE}"),
                ("TRICK", "${infra.pg.TRICK}"),
                ("VARS", "${infra.shared.HOST}"),
            ]),
            // A service of the project itself with the same name must not be what infra means.
            ("redis", &[("PORT", "1")]),
            ("shared", &[("HOST", "own")]),
            ("infra.pg", &[
                ("URL", "pg://${shared.HOST}:${redis.PORT}"),
                ("FAR", "${gone.X}"),
                ("CIRCLE", "${redis.BACK}"),
                ("TRICK", "$${redis.PORT}"),
            ]),
            ("infra.redis", &[("PORT", "6379"), ("BACK", "${pg.CIRCLE}")]),
            ("infra.shared", &[("HOST", "10.0.0.5")]),
        ]);
        assert_eq!(one(&s, "URL").unwrap(), "pg://10.0.0.5:6379");
        assert_eq!(one(&s, "VARS").unwrap(), "10.0.0.5");
        assert_eq!(one(&s, "TRICK").unwrap(), "${redis.PORT}", "what was inserted is never read again, also across projects");
        assert_eq!(one(&s, "NONE"), broken("${other.pg.URL}", "names no service of a shared project on this server"));
        assert_eq!(one(&s, "INSIDE"), broken("${infra.gone.X}", "names a service that does not exist"));
        assert_eq!(one(&s, "CIRCLE"), broken("${infra.pg.CIRCLE}", "leads back to itself"));
        assert_eq!(borrowed(&s, "web").keys().collect::<Vec<_>>(), ["infra.pg.TRICK", "infra.pg.URL", "infra.redis.PORT", "infra.shared.HOST"]);
    }
}
