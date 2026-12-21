use std::net::SocketAddr;
use std::time::Duration;

const DEFAULT_INTERVAL_MS: u64 = 1000;
const DEFAULT_PROCESS_INTERVAL_MS: u64 = 3000;
const DEFAULT_TOP_PROCESSES: u16 = 15;
const DEFAULT_MAX_LISTENERS: usize = 32;

const HELP_TEXT: &str = "\
Lightweight on-demand Raspberry Pi telemetry service

Usage: pifly [OPTIONS]

Options:
      --bind <ADDR>                    Bind address [env: PIFLY_BIND] [default: 127.0.0.1:9100]
      --interval-ms <MS>               Sampling interval in ms (100..=60000) [env: PIFLY_INTERVAL_MS] [default: 1000]
      --process-interval-ms <MS>       Process rescan interval in ms (100..=60000) [env: PIFLY_PROCESS_INTERVAL_MS] [default: 3000]
      --top-processes <N>              Max top processes in snapshots (0..=500) [env: PIFLY_TOP_PROCESSES] [default: 15]
      --enable-smartctl[=<BOOL>]       Enable smartctl fallback for disk temps [env: PIFLY_ENABLE_SMARTCTL]
      --max-listeners <N>              Max concurrent streaming listeners (1..=1024) [env: PIFLY_MAX_LISTENERS] [default: 32]
      --cors-origin <ORIGIN>           Allowed CORS origin (repeatable or comma-separated) [env: PIFLY_CORS_ORIGIN]
      --allowed-host <HOST>            Allowed Host header hostname or host:port (repeatable or comma-separated) [env: PIFLY_ALLOWED_HOST]
  -h, --help                           Print help
  -V, --version                        Print version
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub bind: SocketAddr,
    pub interval_ms: u64,
    pub process_interval_ms: u64,
    pub top_processes: u16,
    pub enable_smartctl: bool,
    pub max_listeners: usize,
    pub cors_origins: Vec<String>,
    pub allowed_hosts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseOutcome {
    Run(Config),
    ExitOk(String),
}

impl Config {
    pub fn parse() -> Self {
        match Self::parse_from(std::env::args().skip(1), |k| std::env::var(k).ok()) {
            Ok(ParseOutcome::Run(cfg)) => cfg,
            Ok(ParseOutcome::ExitOk(msg)) => {
                print!("{msg}");
                std::process::exit(0);
            }
            Err(err) => {
                eprintln!("error: {err}\n\n{HELP_TEXT}");
                std::process::exit(2);
            }
        }
    }

    pub fn parse_from<I, F>(args: I, env_fn: F) -> Result<ParseOutcome, String>
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
        F: Fn(&str) -> Option<String>,
    {
        let mut cli_bind: Option<SocketAddr> = None;
        let mut cli_interval_ms: Option<u64> = None;
        let mut cli_process_interval_ms: Option<u64> = None;
        let mut cli_top_processes: Option<u16> = None;
        let mut cli_enable_smartctl: Option<bool> = None;
        let mut cli_max_listeners: Option<usize> = None;
        let mut cli_cors_origins: Option<Vec<String>> = None;
        let mut cli_allowed_hosts: Option<Vec<String>> = None;

        let mut iter = args.into_iter();
        while let Some(raw_arg) = iter.next() {
            let arg = raw_arg.as_ref();
            match arg {
                "-h" | "--help" => return Ok(ParseOutcome::ExitOk(HELP_TEXT.to_string())),
                "-V" | "--version" => {
                    return Ok(ParseOutcome::ExitOk(format!(
                        "pifly {}\n",
                        env!("CARGO_PKG_VERSION")
                    )));
                }
                _ => {}
            }

            let (flag, inline_val) = match arg.split_once('=') {
                Some((f, v)) => (f, Some(v)),
                None => (arg, None),
            };

            match flag {
                "--bind" => {
                    let val = next_val(flag, inline_val, &mut iter)?;
                    cli_bind = Some(parse_socket_addr(flag, &val)?);
                }
                "--interval-ms" => {
                    let val = next_val(flag, inline_val, &mut iter)?;
                    cli_interval_ms = Some(parse_u64_range(flag, &val, 100, 60_000)?);
                }
                "--process-interval-ms" => {
                    let val = next_val(flag, inline_val, &mut iter)?;
                    cli_process_interval_ms = Some(parse_u64_range(flag, &val, 100, 60_000)?);
                }
                "--top-processes" => {
                    let val = next_val(flag, inline_val, &mut iter)?;
                    cli_top_processes = Some(parse_u16_range(flag, &val, 0, 500)?);
                }
                "--enable-smartctl" => {
                    let enabled = match inline_val {
                        Some(v) => parse_bool(flag, v)?,
                        None => true,
                    };
                    cli_enable_smartctl = Some(enabled);
                }
                "--max-listeners" => {
                    let val = next_val(flag, inline_val, &mut iter)?;
                    cli_max_listeners = Some(parse_usize_range(flag, &val, 1, 1024)?);
                }
                "--cors-origin" => {
                    let val = next_val(flag, inline_val, &mut iter)?;
                    let list = cli_cors_origins.get_or_insert_with(Vec::new);
                    extend_list(list, &val);
                }
                "--allowed-host" => {
                    let val = next_val(flag, inline_val, &mut iter)?;
                    let list = cli_allowed_hosts.get_or_insert_with(Vec::new);
                    extend_list(list, &val);
                }
                _ => return Err(format!("unknown argument: {arg}")),
            }
        }

        let bind = match cli_bind {
            Some(v) => v,
            None => match env_non_empty(&env_fn, "PIFLY_BIND") {
                Some(v) => parse_socket_addr("PIFLY_BIND", &v)?,
                None => SocketAddr::from(([127, 0, 0, 1], 9100)),
            },
        };

        let interval_ms = match cli_interval_ms {
            Some(v) => v,
            None => match env_non_empty(&env_fn, "PIFLY_INTERVAL_MS") {
                Some(v) => parse_u64_range("PIFLY_INTERVAL_MS", &v, 100, 60_000)?,
                None => DEFAULT_INTERVAL_MS,
            },
        };

        let process_interval_ms = match cli_process_interval_ms {
            Some(v) => v,
            None => match env_non_empty(&env_fn, "PIFLY_PROCESS_INTERVAL_MS") {
                Some(v) => parse_u64_range("PIFLY_PROCESS_INTERVAL_MS", &v, 100, 60_000)?,
                None => DEFAULT_PROCESS_INTERVAL_MS,
            },
        };

        let top_processes = match cli_top_processes {
            Some(v) => v,
            None => match env_non_empty(&env_fn, "PIFLY_TOP_PROCESSES") {
                Some(v) => parse_u16_range("PIFLY_TOP_PROCESSES", &v, 0, 500)?,
                None => DEFAULT_TOP_PROCESSES,
            },
        };

        let enable_smartctl = match cli_enable_smartctl {
            Some(v) => v,
            None => match env_non_empty(&env_fn, "PIFLY_ENABLE_SMARTCTL") {
                Some(v) => parse_bool("PIFLY_ENABLE_SMARTCTL", &v)?,
                None => false,
            },
        };

        let max_listeners = match cli_max_listeners {
            Some(v) => v,
            None => match env_non_empty(&env_fn, "PIFLY_MAX_LISTENERS") {
                Some(v) => parse_usize_range("PIFLY_MAX_LISTENERS", &v, 1, 1024)?,
                None => DEFAULT_MAX_LISTENERS,
            },
        };

        let cors_origins = match cli_cors_origins {
            Some(v) => v,
            None => {
                let mut list = Vec::new();
                if let Some(v) = env_non_empty(&env_fn, "PIFLY_CORS_ORIGIN") {
                    extend_list(&mut list, &v);
                }
                list
            }
        };

        let allowed_hosts = match cli_allowed_hosts {
            Some(v) => v,
            None => {
                let mut list = Vec::new();
                if let Some(v) = env_non_empty(&env_fn, "PIFLY_ALLOWED_HOST") {
                    extend_list(&mut list, &v);
                }
                list
            }
        };

        for host in &allowed_hosts {
            if !crate::api::is_valid_host_entry(host) {
                return Err(format!(
                    "invalid --allowed-host value '{host}': expected hostname or host:port"
                ));
            }
        }

        Ok(ParseOutcome::Run(Config {
            bind,
            interval_ms,
            process_interval_ms,
            top_processes,
            enable_smartctl,
            max_listeners,
            cors_origins,
            allowed_hosts,
        }))
    }

    pub fn sample_interval(&self) -> Duration {
        Duration::from_millis(self.interval_ms)
    }

    pub fn process_interval(&self) -> Duration {
        Duration::from_millis(self.process_interval_ms)
    }
}

fn env_non_empty<F: Fn(&str) -> Option<String>>(env_fn: &F, key: &str) -> Option<String> {
    env_fn(key).filter(|v| !v.trim().is_empty())
}

fn next_val<I>(flag: &str, inline_val: Option<&str>, iter: &mut I) -> Result<String, String>
where
    I: Iterator,
    I::Item: AsRef<str>,
{
    if let Some(v) = inline_val {
        return Ok(v.to_string());
    }
    iter.next()
        .map(|v| v.as_ref().to_string())
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_socket_addr(name: &str, raw: &str) -> Result<SocketAddr, String> {
    raw.trim()
        .parse::<SocketAddr>()
        .map_err(|_| format!("invalid socket address for {name}: '{raw}'"))
}

fn parse_u64_range(name: &str, raw: &str, min: u64, max: u64) -> Result<u64, String> {
    let val = raw
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("invalid integer for {name}: '{raw}'"))?;
    if !(min..=max).contains(&val) {
        return Err(format!("{name} must be in {min}..={max}, got {val}"));
    }
    Ok(val)
}

fn parse_u16_range(name: &str, raw: &str, min: u16, max: u16) -> Result<u16, String> {
    let val = raw
        .trim()
        .parse::<u16>()
        .map_err(|_| format!("invalid integer for {name}: '{raw}'"))?;
    if !(min..=max).contains(&val) {
        return Err(format!("{name} must be in {min}..={max}, got {val}"));
    }
    Ok(val)
}

fn parse_usize_range(name: &str, raw: &str, min: usize, max: usize) -> Result<usize, String> {
    let val = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| format!("invalid integer for {name}: '{raw}'"))?;
    if !(min..=max).contains(&val) {
        return Err(format!("{name} must be in {min}..={max}, got {val}"));
    }
    Ok(val)
}

fn parse_bool(name: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!("invalid boolean for {name}: '{raw}'")),
    }
}

fn extend_list(dest: &mut Vec<String>, raw: &str) {
    for part in raw.split(',') {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            dest.push(trimmed.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn run_cfg(args: &[&str], env: &[(&str, &str)]) -> Config {
        let map: HashMap<&str, String> = env.iter().map(|(k, v)| (*k, (*v).to_string())).collect();
        match Config::parse_from(args, |k| map.get(k).cloned()).expect("expected valid config") {
            ParseOutcome::Run(cfg) => cfg,
            ParseOutcome::ExitOk(msg) => panic!("unexpected ExitOk: {msg}"),
        }
    }

    #[test]
    fn defaults_are_secure_and_expected() {
        let cfg = run_cfg(&[], &[]);
        assert_eq!(cfg.bind, "127.0.0.1:9100".parse::<SocketAddr>().unwrap());
        assert_eq!(cfg.interval_ms, 1000);
        assert_eq!(cfg.process_interval_ms, 3000);
        assert_eq!(cfg.top_processes, 15);
        assert!(!cfg.enable_smartctl);
        assert_eq!(cfg.max_listeners, 32);
        assert!(cfg.cors_origins.is_empty());
        assert!(cfg.allowed_hosts.is_empty());
    }

    #[test]
    fn cli_overrides_and_inline_equals_work() {
        let cfg = run_cfg(
            &[
                "--bind",
                "0.0.0.0:9200",
                "--interval-ms=500",
                "--process-interval-ms",
                "5000",
                "--top-processes=25",
                "--enable-smartctl",
                "--max-listeners=64",
                "--cors-origin",
                "http://localhost:5173",
                "--cors-origin=https://pi.local, https://dash.local",
                "--allowed-host",
                "pi.local",
                "--allowed-host=monitor.example.com, proxy.example.com:8443",
            ],
            &[],
        );
        assert_eq!(cfg.bind, "0.0.0.0:9200".parse::<SocketAddr>().unwrap());
        assert_eq!(cfg.interval_ms, 500);
        assert_eq!(cfg.process_interval_ms, 5000);
        assert_eq!(cfg.top_processes, 25);
        assert!(cfg.enable_smartctl);
        assert_eq!(cfg.max_listeners, 64);
        assert_eq!(
            cfg.cors_origins,
            vec![
                "http://localhost:5173".to_string(),
                "https://pi.local".to_string(),
                "https://dash.local".to_string(),
            ]
        );
        assert_eq!(
            cfg.allowed_hosts,
            vec![
                "pi.local".to_string(),
                "monitor.example.com".to_string(),
                "proxy.example.com:8443".to_string(),
            ]
        );
    }

    #[test]
    fn env_overrides_and_cli_precedence() {
        let env = [
            ("PIFLY_BIND", "127.0.0.1:9111"),
            ("PIFLY_INTERVAL_MS", "2000"),
            ("PIFLY_PROCESS_INTERVAL_MS", "4000"),
            ("PIFLY_TOP_PROCESSES", "40"),
            ("PIFLY_ENABLE_SMARTCTL", "yes"),
            ("PIFLY_MAX_LISTENERS", "16"),
            (
                "PIFLY_CORS_ORIGIN",
                " https://a.example , https://b.example ",
            ),
            ("PIFLY_ALLOWED_HOST", " pi.lan , proxy.lan:8443 "),
        ];

        let from_env = run_cfg(&[], &env);
        assert_eq!(
            from_env.bind,
            "127.0.0.1:9111".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(from_env.interval_ms, 2000);
        assert_eq!(from_env.process_interval_ms, 4000);
        assert_eq!(from_env.top_processes, 40);
        assert!(from_env.enable_smartctl);
        assert_eq!(from_env.max_listeners, 16);
        assert_eq!(
            from_env.cors_origins,
            vec![
                "https://a.example".to_string(),
                "https://b.example".to_string()
            ]
        );
        assert_eq!(
            from_env.allowed_hosts,
            vec!["pi.lan".to_string(), "proxy.lan:8443".to_string()]
        );

        let cli_wins = run_cfg(
            &[
                "--interval-ms=250",
                "--enable-smartctl=false",
                "--max-listeners",
                "8",
                "--cors-origin",
                "https://cli.example",
                "--allowed-host",
                "cli.lan",
            ],
            &env,
        );
        assert_eq!(cli_wins.interval_ms, 250);
        assert!(!cli_wins.enable_smartctl);
        assert_eq!(cli_wins.max_listeners, 8);
        assert_eq!(
            cli_wins.cors_origins,
            vec!["https://cli.example".to_string()]
        );
        assert_eq!(cli_wins.allowed_hosts, vec!["cli.lan".to_string()]);
    }

    #[test]
    fn bool_env_values_are_parsed_strictly() {
        for truthy in ["1", "true", "TRUE", "yes", "on"] {
            let cfg = run_cfg(&[], &[("PIFLY_ENABLE_SMARTCTL", truthy)]);
            assert!(cfg.enable_smartctl, "expected true for {truthy}");
        }
        for falsy in ["0", "false", "FALSE", "no", "off"] {
            let cfg = run_cfg(&[], &[("PIFLY_ENABLE_SMARTCTL", falsy)]);
            assert!(!cfg.enable_smartctl, "expected false for {falsy}");
        }
        let err = Config::parse_from::<[&str; 0], _>([], |k| {
            (k == "PIFLY_ENABLE_SMARTCTL").then(|| "maybe".to_string())
        });
        assert!(err.is_err());
    }

    #[test]
    fn range_and_unknown_flag_validation() {
        assert!(Config::parse_from(["--interval-ms", "99"], no_env).is_err());
        assert!(Config::parse_from(["--interval-ms", "60001"], no_env).is_err());
        assert!(Config::parse_from(["--process-interval-ms", "50"], no_env).is_err());
        assert!(Config::parse_from(["--top-processes", "501"], no_env).is_err());
        assert!(Config::parse_from(["--max-listeners", "0"], no_env).is_err());
        assert!(Config::parse_from(["--max-listeners", "1025"], no_env).is_err());
        assert!(Config::parse_from(["--unknown-flag"], no_env).is_err());
        assert!(Config::parse_from(["--bind"], no_env).is_err());
        assert!(Config::parse_from(["--allowed-host", "https://pi.example.com"], no_env).is_err());
        assert!(Config::parse_from(["--allowed-host", "pi.example.com:0"], no_env).is_err());
        assert!(Config::parse_from(["--allowed-host", "pi.example.com:abc"], no_env).is_err());
        assert!(Config::parse_from(["--allowed-host", "[not-ipv6]"], no_env).is_err());
        assert!(
            Config::parse_from::<[&str; 0], _>([], |k| {
                (k == "PIFLY_ALLOWED_HOST").then(|| "https://bad.example".to_string())
            })
            .is_err()
        );
        let ipv6_cfg = run_cfg(&["--allowed-host", "[2001:db8::1],[2001:db8::2]:8443"], &[]);
        assert_eq!(
            ipv6_cfg.allowed_hosts,
            vec![
                "[2001:db8::1]".to_string(),
                "[2001:db8::2]:8443".to_string()
            ]
        );
    }

    #[test]
    fn help_and_version_return_exit_ok() {
        match Config::parse_from(["--help"], no_env).unwrap() {
            ParseOutcome::ExitOk(text) => assert!(text.contains("--max-listeners")),
            ParseOutcome::Run(_) => panic!("expected ExitOk for --help"),
        }
        match Config::parse_from(["-V"], no_env).unwrap() {
            ParseOutcome::ExitOk(text) => {
                assert_eq!(text, format!("pifly {}\n", env!("CARGO_PKG_VERSION")));
            }
            ParseOutcome::Run(_) => panic!("expected ExitOk for -V"),
        }
    }
}
