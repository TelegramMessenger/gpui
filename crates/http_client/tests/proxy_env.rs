use std::{env, process::Command};

use gpui_http_client::read_proxy_from_env;

const EXPECTED: &str = "GPUI_TEST_EXPECTED_PROXY";
const PROXY_VARIABLES: &[&str] = &[
    "ALL_PROXY",
    "all_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
];

/// The environment is process-wide, so each case reads it in a child process.
#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "the test thread has nothing else to do while the child runs"
)]
fn proxy_from_env() {
    if let Ok(expected) = env::var(EXPECTED) {
        let proxy = read_proxy_from_env().map_or_else(|| "none".to_string(), |url| url.to_string());
        assert_eq!(proxy, expected);
        return;
    }

    let cases: &[(&[(&str, &str)], &str)] = &[
        (&[], "none"),
        (&[("HTTPS_PROXY", "")], "none"),
        (
            &[("ALL_PROXY", ""), ("HTTPS_PROXY", "http://proxy.test:3128")],
            "http://proxy.test:3128/",
        ),
        (
            &[("ALL_PROXY", "socks5://proxy.test:1080")],
            "socks5://proxy.test:1080",
        ),
        (
            &[("HTTPS_PROXY", "proxy.test:3128")],
            "http://proxy.test:3128/",
        ),
        (
            &[("HTTPS_PROXY", "127.0.0.1:3128")],
            "http://127.0.0.1:3128/",
        ),
        (&[("HTTPS_PROXY", "[::1]:3128")], "http://[::1]:3128/"),
        (&[("HTTP_PROXY", "proxy.test")], "http://proxy.test/"),
        (
            &[("HTTP_PROXY", "user@proxy.test:3128")],
            "http://user@proxy.test:3128/",
        ),
    ];

    let test_binary = env::current_exe().expect("path of the test binary");
    let mut failures = Vec::new();
    for &(variables, expected) in cases {
        let mut command = Command::new(&test_binary);
        command
            .args(["--exact", "proxy_from_env"])
            .env(EXPECTED, expected);
        for variable in PROXY_VARIABLES {
            command.env_remove(variable);
        }
        let output = command
            .envs(variables.iter().copied())
            .output()
            .expect("run the test binary");
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() || !stdout.contains("1 passed") {
            failures.push(format!("{variables:?}: {stdout}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
