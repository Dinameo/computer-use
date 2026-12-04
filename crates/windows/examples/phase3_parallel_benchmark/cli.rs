use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ScenarioId {
    S1,
    S2,
    S3,
    S4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Benchmark,
    FixtureServer,
    S5Direct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixtureProfileArg {
    Light,
    Heavy,
}

#[derive(Debug, Clone)]
pub struct BenchConfig {
    pub mode: RunMode,
    pub iterations: usize,
    pub warmup: usize,
    pub n_values: Vec<usize>,
    pub scenarios: BTreeSet<ScenarioId>,
    pub headed_physical: bool,
    pub json_out: Option<PathBuf>,
    pub fixture_count: usize,
    pub fixture_profile: FixtureProfileArg,
    pub hwnds: Vec<u64>,
}

impl BenchConfig {
    pub fn parse() -> Result<Self, String> {
        let mut mode = RunMode::Benchmark;
        let mut iterations = 30usize;
        let mut warmup = 5usize;
        let mut n_values: Option<Vec<usize>> = None;
        let mut scenarios: Option<BTreeSet<ScenarioId>> = None;
        let mut headed_physical = false;
        let mut json_out: Option<PathBuf> = None;
        let mut fixture_count = 8usize;
        let mut fixture_profile = FixtureProfileArg::Light;
        let mut hwnds: Vec<u64> = Vec::new();

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--help" | "-h" => {
                    print_usage();
                    std::process::exit(0);
                }
                "--physical-overlay" => headed_physical = true,
                "--fixture-server" => mode = RunMode::FixtureServer,
                "--s5-direct" => mode = RunMode::S5Direct,
                "--iterations" => {
                    let val = next_value(&mut args, "--iterations")?;
                    iterations = parse_positive_usize(&val, "--iterations")?;
                }
                "--warmup" => {
                    let val = next_value(&mut args, "--warmup")?;
                    warmup = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid --warmup value '{val}'"))?;
                }
                "--n" | "--agents" => {
                    let val = next_value(&mut args, &arg)?;
                    n_values = Some(parse_n_list(&val)?);
                }
                "--scenarios" => {
                    let val = next_value(&mut args, "--scenarios")?;
                    scenarios = Some(parse_scenarios(&val)?);
                }
                "--json-out" => {
                    let val = next_value(&mut args, "--json-out")?;
                    json_out = Some(PathBuf::from(val));
                }
                "--count" => {
                    let val = next_value(&mut args, "--count")?;
                    fixture_count = parse_positive_usize(&val, "--count")?;
                }
                "--profile" => {
                    let val = next_value(&mut args, "--profile")?;
                    fixture_profile = parse_profile(&val)?;
                }
                "--hwnds" => {
                    let val = next_value(&mut args, "--hwnds")?;
                    hwnds = parse_hwnd_list(&val)?;
                }
                other => {
                    if let Some(val) = other.strip_prefix("--iterations=") {
                        iterations = parse_positive_usize(val, "--iterations")?;
                    } else if let Some(val) = other.strip_prefix("--warmup=") {
                        warmup = val
                            .parse::<usize>()
                            .map_err(|_| format!("invalid --warmup value '{val}'"))?;
                    } else if let Some(val) = other
                        .strip_prefix("--n=")
                        .or_else(|| other.strip_prefix("--agents="))
                    {
                        n_values = Some(parse_n_list(val)?);
                    } else if let Some(val) = other.strip_prefix("--scenarios=") {
                        scenarios = Some(parse_scenarios(val)?);
                    } else if let Some(val) = other.strip_prefix("--json-out=") {
                        json_out = Some(PathBuf::from(val));
                    } else if let Some(val) = other.strip_prefix("--count=") {
                        fixture_count = parse_positive_usize(val, "--count")?;
                    } else if let Some(val) = other.strip_prefix("--profile=") {
                        fixture_profile = parse_profile(val)?;
                    } else if let Some(val) = other.strip_prefix("--hwnds=") {
                        hwnds = parse_hwnd_list(val)?;
                    } else {
                        return Err(format!("unknown argument '{other}' (pass --help for usage)"));
                    }
                }
            }
        }

        let default_n = match mode {
            RunMode::S5Direct => vec![1, 4, 8],
            RunMode::Benchmark | RunMode::FixtureServer => vec![1, 2, 4, 8],
        };
        let n_values = n_values.unwrap_or(default_n);
        let scenarios = scenarios.unwrap_or_else(|| {
            [
                ScenarioId::S1,
                ScenarioId::S2,
                ScenarioId::S3,
                ScenarioId::S4,
            ]
            .into_iter()
            .collect()
        });

        Ok(Self {
            mode,
            iterations,
            warmup,
            n_values,
            scenarios,
            headed_physical,
            json_out,
            fixture_count,
            fixture_profile,
            hwnds,
        })
    }

    pub fn s3_n_values(&self) -> Vec<usize> {
        let mut filtered: Vec<usize> = self.n_values.iter().copied().filter(|&n| n >= 2).collect();
        if filtered.is_empty() {
            filtered = vec![2, 4, 8];
        }
        filtered
    }

    pub fn s4_n_values(&self) -> Vec<usize> {
        let mut filtered: Vec<usize> = self.n_values.iter().copied().filter(|&n| n >= 4).collect();
        if filtered.is_empty() {
            filtered = vec![4, 8];
        }
        filtered
    }
}

fn next_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_positive_usize(raw: &str, flag: &str) -> Result<usize, String> {
    let parsed = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| format!("invalid {flag} value '{raw}'"))?;
    if parsed == 0 {
        return Err(format!("{flag} must be >= 1"));
    }
    Ok(parsed)
}

fn parse_n_list(raw: &str) -> Result<Vec<usize>, String> {
    let mut values = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let n = parse_positive_usize(trimmed, "--n")?;
        if !values.contains(&n) {
            values.push(n);
        }
    }
    if values.is_empty() {
        return Err("--n must contain at least one positive integer".to_owned());
    }
    Ok(values)
}

fn parse_scenarios(raw: &str) -> Result<BTreeSet<ScenarioId>, String> {
    let mut set = BTreeSet::new();
    for part in raw.split(',') {
        match part.trim().to_ascii_lowercase().as_str() {
            "s1" => {
                set.insert(ScenarioId::S1);
            }
            "s2" => {
                set.insert(ScenarioId::S2);
            }
            "s3" => {
                set.insert(ScenarioId::S3);
            }
            "s4" => {
                set.insert(ScenarioId::S4);
            }
            "all" => {
                set.insert(ScenarioId::S1);
                set.insert(ScenarioId::S2);
                set.insert(ScenarioId::S3);
                set.insert(ScenarioId::S4);
            }
            "" => {}
            other => {
                return Err(format!(
                    "unknown scenario '{other}' (expected s1, s2, s3, s4, or all)"
                ));
            }
        }
    }
    if set.is_empty() {
        return Err("--scenarios must select at least one scenario".to_owned());
    }
    Ok(set)
}

fn parse_profile(raw: &str) -> Result<FixtureProfileArg, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "light" => Ok(FixtureProfileArg::Light),
        "heavy" => Ok(FixtureProfileArg::Heavy),
        other => Err(format!(
            "unknown --profile '{other}' (expected light or heavy)"
        )),
    }
}

fn parse_hwnd_list(raw: &str) -> Result<Vec<u64>, String> {
    let mut list = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed = if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
        {
            u64::from_str_radix(hex, 16)
        } else if let Some(rest) = trimmed.strip_prefix("w-") {
            rest.parse::<u64>()
        } else {
            trimmed.parse::<u64>()
        }
        .map_err(|_| format!("invalid hwnd '{trimmed}' in --hwnds"))?;
        if parsed == 0 {
            return Err("hwnd must be non-zero".to_owned());
        }
        list.push(parsed);
    }
    if list.is_empty() {
        return Err("--hwnds must contain at least one window handle".to_owned());
    }
    Ok(list)
}

fn print_usage() {
    println!(
        "phase3_parallel_benchmark — Phase 3 multi-agent parallel benchmark suite (S1-S4 + S5 direct)

USAGE:
  phase3_parallel_benchmark [OPTIONS]

OPTIONS:
  --iterations <K>      Measured iterations per step (default: 30)
  --warmup <W>          Warmup iterations per step (default: 5)
  --n <CSV>             Agent concurrency matrix (default: 1,2,4,8; S5 direct: 1,4,8)
  --scenarios <CSV>     Comma-separated scenarios: s1,s2,s3,s4,all (default: s1,s2,s3,s4)
  --physical-overlay    Opt in to physical/overlay mode (default: 100% headless)
  --json-out <PATH>     Write structured JSON report to PATH
  --fixture-server      Launch N live Win32 fixture windows and wait for stdin EOF
  --count <N>           Window count for --fixture-server (default: 8)
  --profile <MODE>      Fixture profile for --fixture-server: light|heavy (default: light)
  --s5-direct           Run S5 Direct Rust Executor benchmark (optionally with --hwnds)
  --hwnds <CSV>         Comma-separated HWNDs for --s5-direct
  -h, --help            Print this help text"
    );
}
