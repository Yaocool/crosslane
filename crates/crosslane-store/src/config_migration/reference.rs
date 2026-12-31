//! Keep examples inert and avoid suggesting duplicate declarations.
use std::collections::BTreeMap;

use anyhow::Result;
use crosslane_core::config::expanded_scheduling_fields;
use toml::{Table, Value};

// After adding models.disabled, following the old instructions would
// declare it twice. Only edit the original comment on dynamic_discovery.
pub(super) fn update_disabled_hint(root: &mut toml_edit::Table) {
    const OLD: &str = "# 默认不禁用模型；取消下一行注释可启用示例规则。\n# disabled = [\"claude-sonnet-4.6\", \"gpt-4.1\"]\n";
    const NEW: &str = "# 默认不禁用模型。需要时可在 models.disabled 中填入 [\"claude-sonnet-4.6\", \"gpt-4.1\"]。\n";
    let Some(mut key) = root
        .get_mut("models")
        .and_then(toml_edit::Item::as_table_mut)
        .and_then(|table| table.key_mut("dynamic_discovery"))
    else {
        return;
    };
    let decor = key.leaf_decor_mut();
    if let Some(prefix) = decor.prefix().and_then(|prefix| prefix.as_str()) {
        let prefix = prefix.replace("\r\n", "\n");
        if prefix.contains(OLD) {
            decor.set_prefix(prefix.replace(OLD, NEW));
        }
    }
}

// Exact commented catalog shipped in v2.6.0 through v2.7.2.
const OLD_CATALOG: &str = r#"# [pool.untagged.catalog]
# absence_confirmations = 2
# confirmation_interval_seconds = 20
# refresh_seconds = 30
# max_requests_per_second = 12   # 单实例目录请求上限，含分页和批量刷新
# max_stale_seconds = 900"#;

#[derive(Default)]
struct Section {
    start: usize,
    end: usize,
    assignments: String,
}

fn sections(raw: &str) -> (&str, BTreeMap<&str, Section>) {
    let mut name = None;
    let mut sections = BTreeMap::<_, Section>::new();
    let mut current = None;
    let mut offset = 0;
    for line in raw.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let Some(comment) = line.trim().strip_prefix('#').map(str::trim) else {
            if !line.trim().is_empty() {
                current = None;
            }
            continue;
        };
        if comment.starts_with('[') {
            let header = comment.split('#').next().unwrap().trim();
            let Some(path) = header
                .strip_prefix("[pool.")
                .and_then(|s| s.strip_suffix(']'))
            else {
                current = None;
                continue;
            };
            let alias = path.split('.').next().unwrap();
            if !matches!(alias, "scheduling" | "untagged")
                || name.is_some_and(|existing| alias != existing)
                // A comment-looking block can be inside a multiline notice.
                || (current.is_none() && raw[..start].parse::<Table>().is_err())
            {
                current = None;
                continue;
            }
            name = Some(alias);
            let section = sections.entry(header).or_default();
            section.start = start;
            section.end = offset;
            current = Some(section);
        } else if let Some(section) = current.as_mut() {
            // Prose can also contain '='. Only collect actual assignments.
            if comment.contains('=') && comment.parse::<Table>().is_ok() {
                section.assignments.push_str(comment);
                section.assignments.push('\n');
                section.end = offset;
            }
        }
    }
    (name.unwrap_or("scheduling"), sections)
}

// Expand the entire example in one pass. Nested rotation settings also
// imply defaults (e.g. a 17-minute shift cannot use the normal 10-minute
// interval). A table defined inline or with dotted keys is already owned
// by that assignment and must not be redeclared as a separate section.
fn implied_fields(
    name: &str,
    sections: &BTreeMap<&str, Section>,
    policy: &mut Value,
) -> Option<serde_json::Value> {
    let mut example = String::new();
    for (header, section) in sections {
        example.push_str(header);
        example.push('\n');
        example.push_str(&section.assignments);
        let mut path = header.trim_end_matches(']').split('.').skip(2);
        if let Some(table) = path
            .try_fold(&mut *policy, |node, key| node.get_mut(key))
            .and_then(Value::as_table_mut)
        {
            let settings = section.assignments.parse::<Table>().ok()?;
            table.retain(|key, _| !settings.contains_key(key));
        }
    }
    let settings: serde_json::Value = toml::from_str(&example).ok()?;
    expanded_scheduling_fields(settings["pool"][name].clone()).ok()
}

pub(super) fn complete(text: &mut String, mut policy: Value) -> Result<bool> {
    let (name, sections) = sections(text);
    // Replace only the complete unedited factory comment. Never update an
    // explicit value, a custom example or text inside a multiline string.
    let legacy = sections
        .get("[pool.untagged.catalog]")
        .filter(|s| text[s.start..s.end].trim_end().replace("\r\n", "\n") == OLD_CATALOG);
    // A preceding section can end exactly where the stock catalog starts.
    // Apply ranges backwards, replacing the catalog before inserting there.
    let mut edits = BTreeMap::<(usize, usize), String>::new();
    if let Some(section) = legacy {
        let mut updated = OLD_CATALOG.to_owned();
        for (key, old) in [
            ("confirmation_interval_seconds", 20),
            ("refresh_seconds", 30),
            ("max_requests_per_second", 12),
        ] {
            updated = updated.replace(
                &format!("{key} = {old}"),
                &format!("{key} = {}", policy["catalog"][key]),
            );
        }
        let end = text[..section.end].trim_end_matches(['\r', '\n']).len();
        edits.insert((section.start, end), updated);
    }
    let implied = if sections.is_empty() {
        serde_json::Value::Null
    } else if let Some(fields) = implied_fields(name, &sections, &mut policy) {
        fields
    } else {
        // An incomplete or conflicting operator example is not a reason to
        // block migration or append competing definitions.
        return Ok(false);
    };
    let document = Table::from_iter([(
        "pool".into(),
        Value::Table(Table::from_iter([(name.into(), policy)])),
    )]);
    let mut extra = String::new();
    if sections.is_empty() {
        extra.push_str(
            "\n# 可选 Kiro 调度，以下均为注释。使用 crosslane pool scheduling observe 开始观察。\n",
        );
    }
    let mut inherited = &implied;
    let mut current = None;
    for line in toml::to_string(&document)?
        .lines()
        .filter(|l| !l.is_empty())
    {
        if line.starts_with('[') {
            if !line.starts_with("[pool.") {
                continue;
            }
            inherited = line
                .trim_end_matches(']')
                .split('.')
                .skip(2)
                .fold(&implied, |fields, name| &fields[name]);
            current = sections.get(line);
            if current.is_some() {
                continue;
            }
        }
        if let Some((key, _)) = line.split_once('=') {
            let key = key.trim();
            if inherited.get(key).is_some() {
                continue;
            }
        }
        let output = match current {
            Some(s) => edits.entry((s.end, s.end)).or_default(),
            None => &mut extra,
        };
        output.push_str("# ");
        output.push_str(line);
        output.push('\n');
    }
    if !extra.is_empty() {
        let end = sections.values().map(|s| s.end).max().unwrap_or(text.len());
        edits.entry((end, end)).or_default().push_str(&extra);
    }
    let changed = !edits.is_empty();
    for ((offset, end), mut addition) in edits.into_iter().rev() {
        if !text[..offset].ends_with('\n') && offset != 0 {
            addition.insert(0, '\n');
        }
        text.replace_range(offset..end, &addition);
    }
    Ok(changed)
}
