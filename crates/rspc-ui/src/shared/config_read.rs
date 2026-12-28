use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::{
    config::{
        Config, ConfigFile,
        cli::Args,
        cli_config::{CliConfig, CliConfigFile},
        theme::UiConfigFile,
    },
    shared::paths::{config_paths, theme_paths},
};

#[derive(Error, Debug)]
pub enum ConfigReadError {
    #[error("Deserialization error, {0}")]
    Deserialization(#[from] serde_path_to_error::Error<ron::Error>),
    #[error("Failed to deserialize ron config file, {0}")]
    Ron(#[from] ron::error::SpannedError),
    #[error("Configuration file not found at any of the possible paths")]
    ConfigNotFound,
    #[error("Theme file not found at any of the possible paths")]
    ThemeNotFound,
    #[error("IO error, {0}")]
    Io(#[from] std::io::Error),
    #[error("No configuration paths available")]
    NoConfigPaths,
    #[error("{0:?}")]
    Conversion(#[from] anyhow::Error),
}

fn find_config(cli_arg_config_path: Option<&Path>) -> Result<PathBuf, ConfigReadError> {
    let config_paths = config_paths(cli_arg_config_path);
    if config_paths.is_empty() {
        return Err(ConfigReadError::NoConfigPaths);
    }
    find_first_existing_path(config_paths).ok_or(ConfigReadError::ConfigNotFound)
}

pub fn read_cli_config(
    cli_arg_config_path: Option<&Path>,
    cli_arg_address: Option<String>,
    cli_arg_password: Option<String>,
) -> Result<CliConfig, ConfigReadError> {
    let chosen_config_path = find_config(cli_arg_config_path)?;

    let config: CliConfigFile = read_ron_file(&chosen_config_path)?;

    Ok(config.into_config(cli_arg_address, cli_arg_password))
}

pub fn read_config_for_debuginfo(
    cli_arg_config_path: Option<&Path>,
    cli_arg_theme_path: Option<&Path>,
    cli_arg_address: Option<String>,
    cli_arg_password: Option<String>,
) -> Result<(ConfigFile, Config, PathBuf), ConfigReadError> {
    let chosen_config_path = find_config(cli_arg_config_path)?;

    let config = read_config_file(&chosen_config_path)?;
    // The panes in the config can refer to components of the theme
    let theme = read_theme(
        cli_arg_theme_path,
        config.theme.as_deref(),
        &chosen_config_path,
    )?;

    Ok((
        config.clone(),
        config.into_config(theme.try_into()?, cli_arg_address, cli_arg_password, false)?,
        chosen_config_path,
    ))
}

pub struct ConfigResult {
    pub config: Config,
    pub config_path: Option<PathBuf>,
}

pub fn read_config_and_theme(args: &Args) -> Result<ConfigResult, ConfigReadError> {
    if args.clean {
        return Ok(ConfigResult {
            config: Config::default_with_album_art_check()?,
            config_path: None,
        });
    }

    let chosen_config_path = find_config(args.config.as_deref())?;

    let config = read_config_file(&chosen_config_path)?;

    let theme = read_theme(
        args.theme.as_deref(),
        config.theme.as_deref(),
        &chosen_config_path,
    )?;
    let theme = theme.try_into().map_err(ConfigReadError::Conversion)?;

    Ok(ConfigResult {
        config: config
            .into_config(theme, args.address.clone(), args.password.clone(), false)
            .map_err(ConfigReadError::Conversion)?,
        config_path: Some(chosen_config_path),
    })
}

/// The theme from the command line, or the one named in the config, or the
/// default one.
pub fn read_theme(
    cli_arg_theme: Option<&Path>,
    theme_name: Option<&str>,
    config_path: &Path,
) -> Result<UiConfigFile, ConfigReadError> {
    let theme_paths = match (cli_arg_theme, theme_name) {
        (Some(path), _) => vec![path.to_path_buf()],
        (None, Some(name)) => theme_paths(None, config_path, name),
        (None, None) => return Ok(UiConfigFile::default()),
    };
    let path = find_first_existing_path(theme_paths).ok_or(ConfigReadError::ThemeNotFound)?;
    read_theme_file(&path)
}

fn read_ron_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, ConfigReadError> {
    let buf = std::fs::read(path)?;
    let mut de = ron::de::Deserializer::from_bytes(&buf)?;
    let config = serde_path_to_error::deserialize(&mut de)?;
    // Files like this have always been accepted
    if let Err(err) = de.end().map_err(|err| de.span_error(err)) {
        log::warn!(path:?, err:%; "Ignoring everything after the end of the config");
    }
    Ok(config)
}

pub fn read_config_file(path: &Path) -> Result<ConfigFile, ConfigReadError> {
    read_ron_file(path)
}

pub fn read_theme_file(path: &Path) -> Result<UiConfigFile, ConfigReadError> {
    read_ron_file(path)
}

pub fn find_first_existing_path(paths: Vec<PathBuf>) -> Option<PathBuf> {
    paths.into_iter().find(|path| path.exists())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn text_after_the_closing_bracket_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ron");
        std::fs::write(&path, "(volume_step: 7)\n)\nleftover").unwrap();
        let expected: ConfigFile = ron::from_str("(volume_step: 7)").unwrap();

        assert_eq!(read_config_file(&path).unwrap(), expected);
    }

    #[test]
    fn debuginfo_reads_the_shipped_config_with_its_theme() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ron");
        std::fs::create_dir(dir.path().join("themes")).unwrap();
        std::fs::write(&path, include_str!("../../../../config/config.ron")).unwrap();
        std::fs::write(
            dir.path().join("themes/default.ron"),
            include_str!("../../../../config/themes/default.ron"),
        )
        .unwrap();

        read_config_for_debuginfo(Some(&path), None, None, None).unwrap();
    }

    #[test]
    fn theme_from_the_command_line_wins() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.ron");
        let theme_path = dir.path().join("cli.ron");
        std::fs::write(&theme_path, "(draw_borders: false)").unwrap();
        let themed: UiConfigFile = ron::from_str("(draw_borders: false)").unwrap();

        for name in [None, Some("missing")] {
            assert_eq!(
                read_theme(Some(&theme_path), name, &config_path).unwrap(),
                themed
            );
        }
        assert_eq!(read_theme(None, Some("cli"), &config_path).unwrap(), themed);
        assert_eq!(
            read_theme(None, None, &config_path).unwrap(),
            UiConfigFile::default()
        );
        assert!(matches!(
            read_theme(None, Some("missing"), &config_path),
            Err(ConfigReadError::ThemeNotFound)
        ));
    }
}
