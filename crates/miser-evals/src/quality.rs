use serde::Deserialize;
use serde_json::Value;
use std::{
    fs::File,
    io::{BufRead, BufReader},
};

#[derive(Debug, Deserialize)]
struct QualityCase {
    id: String,
    task: String,
    required: Vec<String>,
}

pub fn run(path: &str) -> anyhow::Result<()> {
    let reader = BufReader::new(File::open(path)?);
    let cases: Vec<QualityCase> = reader
        .lines()
        .map(|line| Ok(serde_json::from_str(&line?)?))
        .collect::<anyhow::Result<_>>()?;
    let mut total = 0.0;
    let mut scored = 0;
    for case in &cases {
        let key = format!("MISER_QUALITY_OUTPUT_{}", case.id);
        let content = match std::env::var(&key) {
            Ok(content) => content,
            Err(std::env::VarError::NotPresent) => {
                println!("{} unscored (set {key} to supply a completion)", case.id);
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        scored += 1;
        let normalized = content.to_lowercase();
        let covered = case
            .required
            .iter()
            .filter(|term| normalized.contains(&term.to_lowercase()))
            .count();
        let mut score = covered as f32 / case.required.len().max(1) as f32;
        if case.task == "structured" && serde_json::from_str::<Value>(&content).is_err() {
            score *= 0.25;
        }
        total += score;
        println!(
            "{} score={:.3} coverage={}/{}",
            case.id,
            score,
            covered,
            case.required.len()
        );
    }
    if scored == 0 {
        println!("quality_score=n/a cases={} scored=0", cases.len());
    } else {
        println!(
            "quality_score={:.4} cases={} scored={scored}",
            total / scored as f32,
            cases.len()
        );
    }
    Ok(())
}
