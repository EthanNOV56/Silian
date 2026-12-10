//! Consume normalized source/reader vectors emitted by the independent Si scenario generator.
use serde::Deserialize;
use silian_policy::Scope;
use std::io::{self, BufRead};

#[derive(Deserialize)]
struct Record {
    record_id: String,
    visibility: String,
    subject_person: Option<String>,
    source_conversation: Option<String>,
    legacy: bool,
    valid: bool,
}
#[derive(Deserialize)]
struct Reader {
    kind: String,
    person: Option<String>,
    conversation: Option<String>,
    group_access: Vec<String>,
    valid: bool,
}
#[derive(Deserialize)]
struct Case {
    reader: Reader,
    records: Vec<Record>,
    expected: Vec<String>,
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut cases = 0;
    let mut pairs = 0;
    for line in io::stdin().lock().lines() {
        let c: Case = serde_json::from_str(&line?)?;
        let mut actual = Vec::new();
        for r in c.records {
            pairs += 1;
            if r.valid
                && c.reader.valid
                && let Some(scope) = Scope::from_metadata(
                    &r.visibility,
                    r.subject_person.as_deref(),
                    r.source_conversation.as_deref(),
                    r.legacy,
                )
                && scope.allows_rooms(
                    c.reader.kind == "private",
                    c.reader.person.as_deref(),
                    c.reader.conversation.as_deref().unwrap_or(""),
                    &c.reader.group_access,
                )
            {
                actual.push(r.record_id)
            }
        }
        actual.sort();
        if actual != c.expected {
            return Err(
                format!("case {cases} expected {:?} actual {:?}", c.expected, actual).into(),
            );
        }
        cases += 1;
    }
    if cases == 0 {
        return Err("no oracle vectors".into());
    }
    println!("cases={cases} reader_source_pairs={pairs} differences=0");
    Ok(())
}
