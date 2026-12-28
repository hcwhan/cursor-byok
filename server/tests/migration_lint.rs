//! Checks migration identities and rejects unsafe forward DDL.
use regex::Regex;
use sha2::{Digest, Sha256};
use std::{collections::HashSet, fs, path::Path};

fn check_sql(sql: &str) -> Result<(), String> {
    // Tokenize comments and quoted values before splitting on statement terminators.
    let lexer = Regex::new(r#"(?s)--[^\n]*|/\*.*?\*/|'(?:''|[^'])*'|"(?:""|[^"])*"|\x60[^\x60]*\x60|\[[^\]]*\]|[a-zA-Z0-9_]+|[^\s]"#).unwrap();
    let mut tokens = Vec::new();
    let mut marked = false;
    let mut retired = HashSet::new();
    for m in lexer.find_iter(sql) {
        let t = m.as_str();
        if t.starts_with("--") || t.starts_with("/*") {
            marked |= t.trim_end() == "-- rebuild-ok";
            if let Some(names) = t.trim_end().strip_prefix("-- retire-ok ") {
                retired.extend(names.split_whitespace().map(str::to_ascii_lowercase));
            }
        } else {
            tokens.push(if t.starts_with('\'') {
                "#literal".into()
            } else {
                t.to_ascii_lowercase()
            });
        }
    }
    let statements: Vec<String> = tokens.split(|t| t == ";").map(|s| s.join(" ")).collect();
    let drop = Regex::new(r"^drop table (?:if exists )?([a-z0-9_]+)$").unwrap();
    for (i, s) in statements.iter().enumerate() {
        if s.starts_with("alter table ")
            && s.contains(" add ")
            && s.contains(" not null")
            && (!s.contains(" default ") || format!("{s} ").contains(" default null "))
        {
            return Err(format!("non-null column without non-null default: {s}"));
        }
        if !s.starts_with("drop table ") {
            continue;
        }
        let name = drop
            .captures(s)
            .and_then(|c| c.get(1))
            .ok_or_else(|| s.clone())?
            .as_str();
        if retired.contains(name) {
            continue;
        }
        let new = format!("{name}_new");
        let created = statements[..i]
            .iter()
            .position(|s| s.starts_with(&format!("create table {new} (")));
        let copied = created.is_some_and(|j| {
            statements[j + 1..i].iter().any(|s| {
                s.starts_with(&format!("insert into {new} "))
                    && s.contains(" select ")
                    && format!("{s} ").contains(&format!(" from {name} "))
            })
        });
        if !marked
            || !copied
            || !statements[i + 1..].contains(&format!("alter table {new} rename to {name}"))
        {
            return Err(format!("unverified rebuild: {s}"));
        }
    }
    Ok(())
}

#[test]
fn a_rebuild_marker_does_not_authorize_unrelated_drops() {
    let valid = "-- rebuild-ok\nCREATE TABLE t_new (id INT); INSERT INTO t_new SELECT id FROM t; DROP TABLE t; ALTER TABLE t_new RENAME TO t;";
    assert!(check_sql(valid).is_ok());
    assert!(check_sql(&format!("{valid} DROP TABLE unrelated;")).is_err());
    assert!(check_sql(&valid.replace("-- rebuild-ok", "")).is_err());
    assert!(check_sql("ALTER TABLE t ADD COLUMN n INT NOT NULL /* DEFAULT 0 */").is_err());
    let retired = "-- retire-ok retired_logs\nDROP TABLE retired_logs;";
    assert!(check_sql(retired).is_ok());
    assert!(check_sql(&format!("{retired}\nDROP TABLE unrelated;")).is_err());
    assert!(check_sql("DROP TABLE retired_logs;").is_err());
}

#[test]
fn migrations_are_contiguous_and_only_safe_ddl_is_appended() {
    let mut files: Vec<_> = fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations"))
        .unwrap()
        .map(|f| f.unwrap().path())
        .collect();
    files.sort();
    let pattern = Regex::new(r"^([0-9]{4})_[a-z0-9_]+\.sql$").unwrap();
    for (i, file) in files.iter().enumerate() {
        let name = file.file_name().unwrap().to_str().unwrap();
        let cap = pattern
            .captures(name)
            .unwrap_or_else(|| panic!("invalid migration filename: {name}"));
        assert_eq!(cap[1].parse::<usize>().unwrap(), i + 1, "{name}");
        let sql = fs::read_to_string(file).unwrap().replace("\r\n", "\n");
        // These two published rebuilds predate the marker; never edit their SQLx checksums.
        match i + 1 {
            1 => (),
            4 => assert_eq!(
                hex::encode(Sha256::digest(sql.as_bytes())),
                "b1f0a3c684ba3a1484314b58f2845dbff2ba520789ae5dbd84845c9776a99089"
            ),
            7 => assert_eq!(
                hex::encode(Sha256::digest(sql.as_bytes())),
                "51c6d99d94744b90d4704be54793c78c9681f4f64e8cb491eb1e0dc054810288"
            ),
            _ => check_sql(&sql).unwrap_or_else(|e| panic!("{name}: {e}")),
        }
    }
}
