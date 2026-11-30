//! Variables are edited in the project manifest or applied directly to the hosted environment.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;

use anyhow::{Context as _, Result};
use clap::Subcommand;
use serde_json::{Value, json};
use toml_edit::{DocumentMut, Item, Table, TableLike, value};

use super::{Context, request_json, send};
use crate::commands::app::{
    failure,
    operations::{Variable, VariableChange},
};

const MANIFEST: &str = "boxlite.toml";
type Variables = BTreeMap<String, String>;

#[derive(Debug, Subcommand)]
pub enum Vars {
    /// Show live variables and unpublished local changes. Secret values stay masked.
    List,
    /// Set NAME=VALUE pairs or bind a secret to a variable name.
    Set {
        #[arg(required = true, num_args = 1.., value_name = "NAME[=VALUE]")]
        pairs: Vec<String>,
        /// Read a new App secret from stdin and bind it to one variable name.
        #[arg(long, conflicts_with = "from")]
        secret: bool,
        /// Bind a stored app/NAME or org/NAME secret to one variable name.
        #[arg(long, value_name = "REFERENCE")]
        from: Option<String>,
        /// Apply this change to the hosted environment.
        #[arg(long)]
        online: bool,
    },
    /// Remove variables or secret references.
    Unset {
        #[arg(required = true, num_args = 1..)]
        names: Vec<String>,
        /// Remove the binding and keep the stored secret.
        #[arg(long)]
        secret: bool,
        /// Apply the removal to the hosted environment (one name).
        #[arg(long)]
        online: bool,
    },
}

fn usage(message: &str) -> anyhow::Error {
    failure("usage", message, "see boxlite app vars --help")
}

fn valid_name(name: &str) -> Result<()> {
    let mut bytes = name.bytes();
    if !bytes
        .next()
        .is_some_and(|b| b == b'_' || b.is_ascii_uppercase())
        || !bytes.all(|b| b == b'_' || b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Err(failure(
            "invalid_variable",
            format!("invalid variable name {name:?}"),
            "use uppercase letters, digits and underscores",
        ));
    }
    Ok(())
}

fn validate_reference(reference: &str) -> Result<()> {
    let Some((scope, name)) = reference.split_once('/') else {
        return Err(usage("expected app/NAME or org/NAME"));
    };
    if !matches!(scope, "app" | "org")
        || name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(usage("expected app/NAME or org/NAME"));
    }
    Ok(())
}

fn read_secret() -> Result<String> {
    if io::stdin().is_terminal() {
        return Err(usage("pipe the secret value on stdin"));
    }
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    if input.ends_with('\n') {
        input.pop();
        if input.ends_with('\r') {
            input.pop();
        }
    }
    if input.is_empty() {
        return Err(usage("secret stdin was empty"));
    }
    Ok(input)
}

struct Manifest {
    doc: DocumentMut,
    permissions: fs::Permissions,
}

impl Manifest {
    fn load() -> Result<Self> {
        let file = fs::File::open(MANIFEST).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                failure(
                    "missing_manifest",
                    "boxlite.toml not found",
                    "use your project directory or pass --online",
                )
            } else {
                e.into()
            }
        })?;
        let permissions = file.metadata()?.permissions();
        let source = io::read_to_string(file)?;
        let doc = source
            .parse::<DocumentMut>()
            .map_err(|e| failure("invalid_manifest", e.message(), "fix boxlite.toml"))?;
        Ok(Self { doc, permissions })
    }

    fn table(&mut self, env: &str, section: &str) -> Result<&mut dyn TableLike> {
        let mut table: &mut dyn TableLike = self.doc.as_table_mut();
        let mut path = Vec::new();
        if env != "main" {
            path.extend(["env", env]);
        }
        path.push(section);
        for name in path {
            if !table.contains_key(name) {
                let mut new = Table::new();
                new.set_implicit(true);
                table.insert(name, Item::Table(new));
            }
            table = table
                .get_mut(name)
                .and_then(Item::as_table_like_mut)
                .with_context(|| format!("{name} in {MANIFEST} must be a table"))?;
        }
        Ok(table)
    }

    fn values(&self, env: &str, section: &str) -> Variables {
        let mut values = Variables::new();
        let base = self.doc.as_table();
        let env_table = base
            .get("env")
            .and_then(|e| e.get(env))
            .and_then(Item::as_table_like);
        for table in [Some(base as &dyn TableLike), env_table]
            .into_iter()
            .flatten()
        {
            if let Some(entries) = table.get(section).and_then(Item::as_table_like) {
                for (k, v) in entries.iter() {
                    if let Some(s) = v.as_str() {
                        values.insert(k.to_owned(), s.to_owned());
                    }
                }
            }
        }
        values
    }

    fn set(&mut self, env: &str, name: &str, text: &str, secret: bool) -> Result<()> {
        let (section, opposite) = if secret {
            ("secrets", "variables")
        } else {
            ("variables", "secrets")
        };
        if env != "main" && self.doc.get(opposite).and_then(|t| t.get(name)).is_some() {
            return Err(failure(
                "invalid_manifest",
                format!("{name} is inherited from [{opposite}]"),
                "move the inherited binding into its own environment before changing its type",
            ));
        }
        let owner = if env == "main" {
            Some(self.doc.as_item_mut())
        } else {
            self.doc.get_mut("env").and_then(|e| e.get_mut(env))
        };
        if let Some(other) = owner
            .and_then(|t| t.get_mut(opposite))
            .and_then(Item::as_table_like_mut)
        {
            other.remove(name);
        }
        let table = self.table(env, section)?;
        if let Some(existing) = table.get_mut(name).and_then(Item::as_value_mut) {
            let decor = existing.decor().clone();
            *existing = toml_edit::Value::from(text);
            *existing.decor_mut() = decor;
        } else {
            table.insert(name, value(text));
        }
        Ok(())
    }

    fn save(self) -> Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(".")?;
        temp.as_file().set_permissions(self.permissions)?;
        temp.write_all(self.doc.to_string().as_bytes())?;
        temp.persist(Path::new(MANIFEST))
            .context("save boxlite.toml")?;
        Ok(())
    }
}

async fn apply(ctx: &Context<'_>, body: VariableChange) -> Result<()> {
    let result = request_json(
        ctx.api()
            .await?
            .update_variables(ctx.app()?)?
            .query(&[("env", &ctx.env)])
            .json(&body),
    )
    .await?;
    if ctx.json {
        ctx.print(&result)
    } else {
        println!(
            "submitted configuration change for {}/{}",
            ctx.app()?,
            ctx.env
        );
        Ok(())
    }
}

fn local_result(ctx: &Context<'_>, field: &str, changes: Value) -> Result<()> {
    let mut result = json!({"file": MANIFEST, "env":ctx.env, "comments_dropped":false});
    result[field] = changes;
    if ctx.json {
        ctx.print(&result)
    } else {
        println!(
            "updated {MANIFEST} for {}. Run boxlite app deploy to publish.",
            ctx.env
        );
        Ok(())
    }
}

pub async fn run(ctx: &Context<'_>, args: Vars) -> Result<()> {
    if ctx.link.is_some() {
        ctx.app()?;
    }
    match args {
        Vars::List => list(ctx).await,
        Vars::Set {
            pairs,
            secret,
            from,
            online,
        } if secret || from.is_some() => {
            let [name] = pairs.as_slice() else {
                return Err(usage("supply one variable name when binding a secret"));
            };
            if name.contains('=') {
                return Err(usage(
                    "supply only the variable name; pipe a new secret on stdin",
                ));
            }
            valid_name(name)?;
            bind(ctx, name, from.as_deref(), online).await
        }
        Vars::Set { pairs, online, .. } => {
            let mut values = Variables::new();
            for pair in &pairs {
                let (name, val) = pair
                    .split_once('=')
                    .ok_or_else(|| usage("expected NAME=VALUE"))?;
                valid_name(name)?;
                values.insert(name.to_owned(), val.to_owned());
            }
            if online {
                let body = if values.len() == 1 {
                    let (name, val) = values.into_iter().next().expect("one variable");
                    VariableChange::SetVariable { name, value: val }
                } else {
                    VariableChange::ImportVariables { values }
                };
                return apply(ctx, body).await;
            }
            let mut manifest = Manifest::load()?;
            for (k, v) in &values {
                manifest.set(&ctx.env, k, v, false)?;
            }
            manifest.save()?;
            local_result(ctx, "set", json!(values))
        }
        Vars::Unset {
            names,
            secret,
            online,
        } => {
            for name in &names {
                valid_name(name)?;
            }
            if online {
                let [name] = names.as_slice() else {
                    return Err(usage("online removal applies one variable at a time"));
                };
                return apply(
                    ctx,
                    if secret {
                        VariableChange::RemoveSecret { name: name.clone() }
                    } else {
                        VariableChange::RemoveVariable { name: name.clone() }
                    },
                )
                .await;
            }
            let mut manifest = Manifest::load()?;
            let table = manifest.table(&ctx.env, if secret { "secrets" } else { "variables" })?;
            let removed: Vec<_> = names
                .into_iter()
                .filter(|name| table.remove(name).is_some())
                .collect();
            manifest.save()?;
            local_result(ctx, "unset", json!(removed))
        }
    }
}

async fn bind(ctx: &Context<'_>, name: &str, from: Option<&str>, online: bool) -> Result<()> {
    if let Some(reference) = from {
        validate_reference(reference)?;
    }
    if online {
        let body = match from {
            Some(reference) => VariableChange::ReferenceSecret {
                name: name.into(),
                from: reference.into(),
            },
            None => VariableChange::AddSecret {
                name: name.into(),
                value: read_secret()?,
            },
        };
        return apply(ctx, body).await;
    }

    let mut manifest = Manifest::load()?;
    let stored = name.to_ascii_lowercase().replace('_', "-");
    let reference = from
        .map(str::to_owned)
        .unwrap_or_else(|| format!("app/{stored}"));
    // Validate the local edit before storing anything remotely. Only its reference goes on disk.
    manifest.set(&ctx.env, name, &reference, true)?;
    if from.is_none() {
        let request = ctx.api().await?.set_secret(ctx.app()?, &stored)?;
        send(request.json(&json!({"value": read_secret()?}))).await?;
    }
    manifest.save()?;
    local_result(ctx, "secrets", json!({(name):reference}))
}

async fn list(ctx: &Context<'_>) -> Result<()> {
    let live: Vec<Variable> = send(ctx.api().await?.list_variables(ctx.app()?, &ctx.env)?)
        .await?
        .json()
        .await?;
    let mut rows = Vec::with_capacity(live.len());
    let local = Manifest::load().ok();
    let variables = local
        .as_ref()
        .map(|m| m.values(&ctx.env, "variables"))
        .unwrap_or_default();
    let secrets = local
        .as_ref()
        .map(|m| m.values(&ctx.env, "secrets"))
        .unwrap_or_default();
    let mut names = HashSet::new();
    for mut row in live {
        let name = &row.name;
        names.insert(name.to_owned());
        if row.secret {
            row.value = None;
        }
        let source = row.source.as_str();
        let change = if local.is_none() {
            None
        } else if row.secret && source.starts_with("secret ") {
            match secrets.get(name) {
                None => Some("removed"),
                Some(v) if v != &source[7..] => Some("changed"),
                _ => None,
            }
        } else if source == MANIFEST {
            match variables.get(name) {
                None => Some("removed"),
                Some(v) if row.value.as_deref() != Some(v) => Some("changed"),
                _ => None,
            }
        } else {
            None
        };
        row.extra.insert("local_change".into(), json!(change));
        rows.push(serde_json::to_value(row)?);
    }
    for (k, v) in variables {
        if !names.contains(&k) {
            rows.push(json!({"name":k,"value":v,"source":MANIFEST,"secret":false,"resolved":true,"local_change":"added"}));
        }
    }
    for (k, v) in secrets {
        if !names.contains(&k) {
            rows.push(json!({"name":k,"value":null,"source":format!("secret {v}"),"secret":true,"resolved":false,"local_change":"added"}));
        }
    }
    if ctx.json {
        return ctx.print(&Value::Array(rows));
    }
    if rows.is_empty() {
        println!("no variables");
    }
    for row in rows {
        let displayed = if row["secret"] == true {
            if row["resolved"] == true {
                "********"
            } else {
                "(missing)"
            }
        } else {
            row["value"].as_str().unwrap_or("(set by the platform)")
        };
        let change = row["local_change"]
            .as_str()
            .map(|s| format!("  local: {s}, not published"))
            .unwrap_or_default();
        println!(
            "{}  {displayed}  {}{change}",
            row["name"].as_str().unwrap_or(""),
            row["source"].as_str().unwrap_or("")
        );
    }
    Ok(())
}
