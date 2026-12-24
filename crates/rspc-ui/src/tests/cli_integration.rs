#[cfg(test)]
mod cli_integration_tests {
    use clap::Parser;

    use crate::config::cli::{Args, RemoteCmd};

    #[test]
    fn test_cli_keybind_parsing() {
        let args = Args::try_parse_from(["rspc", "remote", "keybind", "p"])
            .expect("Failed to parse CLI arguments");

        match args.command {
            Some(crate::config::cli::Command::Remote {
                command: RemoteCmd::Keybind { key },
                ..
            }) => {
                assert_eq!(key, "p");
            }
            _ => panic!("Expected Remote Keybind command"),
        }
    }

    #[test]
    fn test_cli_with_pid() {
        let args = Args::try_parse_from(["rspc", "remote", "--pid", "12345", "switchtab", "Queue"])
            .expect("Failed to parse CLI arguments");

        match args.command {
            Some(crate::config::cli::Command::Remote {
                command: RemoteCmd::SwitchTab { tab },
                pid,
            }) => {
                assert_eq!(tab, "Queue");
                assert_eq!(pid, Some(12345));
            }
            _ => panic!("Expected Remote SwitchTab command with PID"),
        }
    }
}
