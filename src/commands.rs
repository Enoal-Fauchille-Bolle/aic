use crate::cli::{Cli, Commands, ConfigCommands};
use crate::config::Config;
use crate::git;
use crate::llm;
use crate::ui;
use anyhow::{Context, Result};
use colored::Colorize;
use dialoguer::{theme::ColorfulTheme, Select};
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::process::Command;
use tempfile::Builder;
use uuid::Uuid;

/// Interactively select a model from the configured models list
pub fn pick_model(config: &mut Config) -> Result<()> {
    if config.models.is_empty() {
        return Err(anyhow::anyhow!(
            "No models configured. Set a list with: aic config set models \"model1, model2\""
        ));
    }

    let current_model = config.get_model().to_string();
    let default_index = config
        .models
        .iter()
        .position(|m| m == &current_model)
        .unwrap_or(0);

    let items: Vec<String> = config
        .models
        .iter()
        .map(|m| {
            if m == &current_model {
                format!("{} (current)", m)
            } else {
                m.clone()
            }
        })
        .collect();

    let selection = Select::with_theme(&ColorfulTheme::default())
        .with_prompt("Select model")
        .items(&items)
        .default(default_index)
        .interact()
        .context("Failed to display model selector")?;

    config.model = Some(config.models[selection].clone());
    Ok(())
}

/// Generate a commit message using AI and optionally execute it and push
pub async fn generate_commit(config: &mut Config, cli: Cli) -> Result<()> {
    // Print header
    ui::print_header();

    // Auto-add changes if requested
    if cli.auto_add {
        println!("{}", "📦 Staging all changes...".blue());
        let status = Command::new("git")
            .args(["add", "."])
            .status()
            .context("Failed to stage changes with git add")?;

        if !status.success() {
            return Err(anyhow::anyhow!("Failed to stage changes with git add"));
        }
    }

    println!("{}", "🔍 Analyzing staged changes...".blue());

    // Get git diff
    let diff: String = git::get_diff().context("Failed to get git diff")?;

    if diff.is_empty() {
        println!(
            "{}",
            "⚠️  No staged changes detected in the git repository.".yellow()
        );
        println!(
            "{}",
            "   Please add your changes with 'git add' first.".yellow()
        );
        return Ok(());
    }

    // Interactive model picker before any command
    if cli.select_model {
        pick_model(&mut *config)?;
    }

    // Get API token
    let api_token = config.get_api_token()?;

    // Use configuration values
    let system_prompt = config.get_system_prompt().to_string();
    let user_prompt = config.get_user_prompt().to_string();
    let api_base_url = config.get_api_base_url().to_string();
    let model_name = config.get_model().to_string();

    // Print configuration information
    println!("{} {}", "🤖 Using model:".blue(), model_name.bright_blue());
    println!("{}", "✨ Generating commit message...".blue());

    // Generate commit message
    let commit_message = llm::generate_commit_message(
        &diff,
        &system_prompt,
        &user_prompt,
        api_token,
        &api_base_url,
        &model_name,
    )
    .await?;

    // Format git commit command for display
    let escaped_message = commit_message.replace("\"", "\\\"");
    let commit_command = format!("git commit -m \"{escaped_message}\"");

    // Only print the command, not the message again
    println!("{}", "📋 Commit command:".green().bold());
    println!("{}", commit_command.bright_white());

    if cli.auto_commit {
        // Non-interactive on purpose: -c means "don't ask me anything"
        execute_commit(&commit_message, false)?;
        // Push changes if auto_push is enabled
        if cli.auto_push {
            git::push_changes()?;
        }
    } else {
        handle_commit_options(&commit_message, cli.auto_push)?;
    }

    Ok(())
}

/// What to do after a `git commit` that failed (e.g. rejected by a git hook)
enum RetryChoice {
    Retry,
    RestageAndRetry,
    Edit,
    Abort,
}

/// Execute the git commit with the provided message.
///
/// When `allow_retry` is set and a terminal is attached, a failed commit (a hook
/// rejecting it, an empty index, ...) opens a menu instead of throwing the
/// message away: the same message can be committed again, possibly after
/// re-staging the files a hook rewrote, or after editing the message itself.
fn execute_commit(commit_message: &str, allow_retry: bool) -> Result<()> {
    let mut message = commit_message.to_string();

    loop {
        println!("\n{}", "🚀 Executing git commit...".blue());

        let status = Command::new("git")
            .arg("commit")
            .arg("-m")
            .arg(&message)
            .status()
            .context("Failed to execute git commit command")?;

        if status.success() {
            println!("{}", "🎉 Commit created successfully!".green().bold());
            return Ok(());
        }

        println!("{}", "❌ Git commit command failed:".red().bold());
        if let Some(code) = status.code() {
            println!("Exit code: {code}");
        }

        if !allow_retry || !io::stdin().is_terminal() {
            print_manual_commit_command(&message);
            anyhow::bail!("Git commit failed");
        }

        match prompt_retry_choice()? {
            RetryChoice::Retry => {}
            RetryChoice::RestageAndRetry => {
                // A failed re-staging is not fatal: fall through to the commit,
                // which fails again and brings the menu (and the message) back.
                if let Err(err) = stage_tracked_changes() {
                    println!("{}", format!("⚠️  {err}").yellow());
                }
            }
            RetryChoice::Edit => {
                message = edit_commit_message(&message)?;
            }
            RetryChoice::Abort => {
                print_manual_commit_command(&message);
                anyhow::bail!("Git commit aborted");
            }
        }
    }
}

/// Ask the user what to do with a commit message git just rejected
fn prompt_retry_choice() -> Result<RetryChoice> {
    loop {
        println!("\n{}", "The commit message was kept.".blue());
        println!("  {} Retry with the same message", "[r]".bright_white());
        println!(
            "  {} Re-stage modified files ('git add -u') and retry",
            "[s]".bright_white()
        );
        println!("  {} Edit the message, then retry", "[e]".bright_white());
        println!("  {} Abort", "[a]".bright_white());
        print!("{} ", "What do you want to do? [R/s/e/a]:".yellow().bold());
        io::stdout().flush()?;

        let mut input = String::new();
        if io::stdin().read_line(&mut input)? == 0 {
            // stdin closed: keep asking would loop forever
            return Ok(RetryChoice::Abort);
        }
        let input = input.trim().to_lowercase();

        if input.is_empty() || input.starts_with('r') {
            return Ok(RetryChoice::Retry);
        } else if input.starts_with('s') {
            return Ok(RetryChoice::RestageAndRetry);
        } else if input.starts_with('e') {
            return Ok(RetryChoice::Edit);
        } else if input.starts_with('a') {
            return Ok(RetryChoice::Abort);
        }

        println!("{}", "⚠️  Invalid option.".yellow());
    }
}

/// Stage the changes hooks made to already tracked files ('git add -u')
fn stage_tracked_changes() -> Result<()> {
    println!("{}", "📦 Re-staging modified files...".blue());

    let status = Command::new("git")
        .args(["add", "-u"])
        .status()
        .context("Failed to stage changes with git add -u")?;

    if !status.success() {
        return Err(anyhow::anyhow!("Failed to stage changes with git add -u"));
    }

    Ok(())
}

/// Print the commit command so a message we could not commit stays recoverable
fn print_manual_commit_command(commit_message: &str) {
    let escaped_message = commit_message.replace('"', "\\\"");

    println!(
        "\n{}",
        "📋 Your commit message is not lost, you can run:".blue()
    );
    println!(
        "{}",
        format!("git commit -m \"{escaped_message}\"").bright_white()
    );
}

/// Handle interactive commit options (execute/modify/cancel)
fn handle_commit_options(commit_message: &str, auto_push: bool) -> Result<()> {
    // Present options including a new "modify" option
    print!("\n{} ", "Execute this commit? [Y/m/n]:".yellow().bold());
    io::stdout().flush()?;

    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let input = input.trim().to_lowercase();

    if input.is_empty() || input.starts_with('y') {
        // Execute directly
        execute_commit(commit_message, true)?;
        // Push if auto_push is enabled and commit was successful
        if auto_push {
            git::push_changes()?;
        }
    } else if input.starts_with('m') {
        // Modify the message before committing
        println!(
            "{}",
            "✏️  Opening editor to modify commit message...".blue()
        );

        let modified_message = edit_commit_message(commit_message)?;

        execute_commit(&modified_message, true)?;
        // Push if auto_push is enabled and commit was successful
        if auto_push {
            git::push_changes()?;
        }
    } else if input.starts_with('n') {
        println!("{}", "📝 Command not executed.".blue());
        println!("{}", "You can copy and modify the command above.".dimmed());
    } else {
        println!("{}", "⚠️  Invalid option. Command not executed.".yellow());
        println!("{}", "You can copy and modify the command above.".dimmed());
    }

    Ok(())
}

/// Open an editor to modify the commit message
fn edit_commit_message(commit_message: &str) -> Result<String> {
    let tmp_dir = Builder::new().prefix("edit_commit").tempdir()?;
    let tmp_file_path = tmp_dir
        .path()
        .join(format!("aic_commit_message_{}.txt", Uuid::new_v4()));

    fs::write(&tmp_file_path, commit_message)
        .context("Failed to create temporary file for editing")?;

    // Get the editor command - prioritize environment variable, then check for vim/vi
    let editor = if let Ok(editor) = env::var("EDITOR") {
        // Use user's preferred editor from environment variable
        editor
    } else {
        // Try to find vim or vi, fall back to nano
        if Command::new("vim").arg("--version").status().is_ok() {
            "vim".to_string()
        } else if Command::new("vi").arg("--version").status().is_ok() {
            "vi".to_string()
        } else {
            "nano".to_string()
        }
    };

    println!(
        "✏️  Opening {} to edit commit message...",
        editor.bright_blue()
    );

    let edit_status = Command::new(&editor)
        .arg(&tmp_file_path)
        .status()
        .context(format!("Failed to open editor ({editor})"))?;

    if !edit_status.success() {
        return Err(anyhow::anyhow!("Editor exited with non-zero status"));
    }

    // Read the modified message
    let modified_message =
        fs::read_to_string(&tmp_file_path).context("Failed to read modified commit message")?;

    // drop tmp file
    drop(tmp_file_path);
    tmp_dir.close()?;

    Ok(modified_message)
}

/// Handle configuration commands
async fn handle_config_command(config: &mut Config, config_cmd: &ConfigCommands) -> Result<()> {
    match config_cmd {
        ConfigCommands::Get { key } => {
            if let Some(value) = config.get(key) {
                println!("{}: {}", key.bright_blue(), value);
            } else {
                println!("{}: {}", key.bright_blue(), "<not set>".dimmed());
            }
        }
        ConfigCommands::Set { key, value } => {
            config.set(key, value.clone())?;

            if let Some(val) = value {
                println!("✓ Set {} to: {val}", key.bright_blue());
            } else {
                println!("✓ Unset {}", key.bright_blue());
            }
        }
        ConfigCommands::Setup {
            api_token,
            api_base_url,
            model,
            system_prompt,
            user_prompt,
        } => {
            println!("{}", "⚙️  Updating configuration...".blue());

            let mut changes = 0;

            // Update each value if provided
            if let Some(token) = api_token {
                config.set("api_token", Some(token.clone()))?;
                // Don't print the full token for security
                let masked_token = if token.len() > 8 {
                    format!("{}•••••", &token[0..4])
                } else {
                    "•••••••".to_string()
                };
                println!("✓ Set api_token to: {masked_token}");
                changes += 1;
            }

            if let Some(url) = api_base_url {
                config.set("api_base_url", Some(url.clone()))?;
                println!("✓ Set api_base_url to: {url}");
                changes += 1;
            }

            if let Some(model_name) = model {
                config.set("model", Some(model_name.clone()))?;
                println!("✓ Set model to: {model_name}");
                changes += 1;
            }

            if let Some(system_prompt) = system_prompt {
                config.set("system_prompt", Some(system_prompt.clone()))?;
                println!("✓ Set system_prompt to: {system_prompt}");
                changes += 1;
            }

            if let Some(users_prompt) = user_prompt {
                config.set("user_prompt", Some(users_prompt.clone()))?;
                println!("✓ Set user_prompt to: {users_prompt}");
                changes += 1;
            }

            if changes == 0 {
                println!("{}", "ℹ️ No changes made to configuration.".blue());
            } else {
                println!("{}", "✨ Configuration updated successfully.".green());
            }
        }
        ConfigCommands::Show => {
            // Get paths for the different config files
            let global_config_path = Config::config_path()?;
            let project_config_path = Config::find_project_config()?;

            // Use the UI module to display configuration information
            let project_path_ref = project_config_path.as_deref();
            ui::print_config_sources(&global_config_path, &project_path_ref);
            ui::print_config_table(&config);
        }
        ConfigCommands::List => {
            // This is just an alias for Show in this implementation
            // Use Box::pin to avoid infinitely sized future from recursion
            Box::pin(handle_config_command(config, &ConfigCommands::Show)).await?;
        }
    }

    Ok(())
}

/// Test API connection and configuration
async fn ping_api(config: &Config) -> Result<()> {
    println!("{}", "🔍 Testing API connection...".blue());

    // Get API token and base URL
    let api_token = config.get_api_token()?;
    let api_base_url = config.get_api_base_url();
    let model = config.get_model();

    println!(
        "{} {}",
        "🌐 API Base URL:".blue(),
        api_base_url.bright_blue()
    );
    println!("{} {}", "🤖 Model:".blue(), model.bright_blue());

    // Create a simple test request
    let client = reqwest::Client::new();
    let endpoint = format!("{}/chat/completions", api_base_url.trim_end_matches('/'));

    let request = serde_json::json!({
        "model": model,
        "messages": [
            {
                "role": "user",
                "content": "Hello"
            }
        ]
    });

    // Send the request
    let response = client
        .post(&endpoint)
        .header("Authorization", format!("Bearer {api_token}"))
        .header("Content-Type", "application/json")
        .json(&request)
        .send()
        .await
        .context("Failed to send request to API")?;

    let status = response.status();
    let response_text = response.text().await?;

    if status.is_success() {
        println!("{}", "✅ API connection successful!".green().bold());
        println!("{}", "✨ Configuration is working correctly.".green());
    } else {
        println!("{}", "❌ API connection failed:".red().bold());
        println!("Status: {status}");
        println!("Error: {response_text}");
    }

    Ok(())
}

/// Process commands or default behavior
pub async fn handle_commands(cli: &Commands, config: &mut Config) -> Result<()> {
    match cli {
        Commands::Ping => {
            ping_api(config).await?;
        }
        Commands::Config(config_cmd) => {
            handle_config_command(config, config_cmd).await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::ConfigCommands;
    use std::env;
    use std::fs;
    use std::fs::File;
    use std::io::Write;
    use tempfile::Builder;

    #[tokio::test]
    async fn test_generate_commit_no_staged_changes() {
        let tmp_dir = Builder::new()
            .prefix("test_generate_commit_no_staged_changes")
            .tempdir()
            .unwrap();
        env::set_current_dir(&tmp_dir).unwrap();

        let result = generate_commit(
            &mut Config::default(),
            Cli {
                auto_add: false,
                auto_commit: false,
                auto_push: false,
                select_model: false,
                command: None,
            },
        )
        .await;

        assert!(result.is_ok());
        assert!(matches!(result, Ok(())));
    }

    #[tokio::test]
    async fn test_generate_commit_no_staged_changes_with_add() {
        let tmp_dir = Builder::new()
            .prefix("test_generate_commit_no_staged_changes_with_add")
            .tempdir()
            .unwrap();
        env::set_current_dir(&tmp_dir).unwrap();

        let result = generate_commit(
            &mut Config::default(),
            Cli {
                auto_add: true,
                auto_commit: false,
                auto_push: false,
                select_model: false,
                command: None,
            },
        )
        .await;
        assert!(result.is_err());

        // Match and check the error message
        if let Err(err) = result {
            assert_eq!(err.to_string(), "Failed to stage changes with git add");
        }
    }

    #[test]
    fn test_execute_commit_success() {
        let tmp_dir = Builder::new()
            .prefix("test_execute_commit_success")
            .tempdir()
            .unwrap();
        env::set_current_dir(&tmp_dir).unwrap();

        // Initialize git repository
        Command::new("git")
            .args(["init"])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();

        // Configure git user so the commit does not depend on the host config
        Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();

        // Create new file
        Command::new("touch")
            .args(["hello.py"])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();

        // Add
        Command::new("git")
            .args(["add", "."])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();

        let status: std::result::Result<(), anyhow::Error> =
            execute_commit("Test commit message", false);
        assert!(status.is_ok());
    }

    #[test]
    fn test_execute_commit_failure_without_retry() {
        let tmp_dir = Builder::new()
            .prefix("test_execute_commit_failure_without_retry")
            .tempdir()
            .unwrap();
        env::set_current_dir(&tmp_dir).unwrap();

        // Initialize git repository, but stage nothing: git commit fails
        Command::new("git")
            .args(["init"])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();

        let result = execute_commit("Test commit message", false);

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().to_string(), "Git commit failed");
    }

    #[test]
    fn test_stage_tracked_changes() {
        let tmp_dir = Builder::new()
            .prefix("test_stage_tracked_changes")
            .tempdir()
            .unwrap();
        env::set_current_dir(&tmp_dir).unwrap();

        Command::new("git")
            .args(["init"])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();

        // Track a file through a first commit
        fs::write(tmp_dir.path().join("hook_target.txt"), "before").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();

        // Simulate a hook rewriting a tracked file, leaving it unstaged
        fs::write(tmp_dir.path().join("hook_target.txt"), "after").unwrap();

        assert!(stage_tracked_changes().is_ok());

        // The rewritten file is now staged again
        let staged = Command::new("git")
            .args(["diff", "--staged", "--name-only"])
            .current_dir(&tmp_dir)
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&staged.stdout).contains("hook_target.txt"));
    }

    #[test]
    fn test_edit_commit_message() {
        let tmp_dir = Builder::new()
            .prefix("test_edit_commit_message")
            .tempdir()
            .unwrap();
        let tmp_file_path = tmp_dir.path().join("aic_commit_message.txt");
        env::set_current_dir(&tmp_dir).unwrap();

        // Write a test commit message to the temporary file
        fs::write(&tmp_file_path, "Test commit message").unwrap();

        // Mock the editor command to simulate editing
        env::set_var("EDITOR", "true");

        let result = edit_commit_message("New test commit message");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "New test commit message");
    }

    #[test]
    fn test_handle_config_command_invalid_key() {
        let mut config = Config::default();
        assert!(config
            .set("random_key", Some("random_value".to_string()))
            .is_err());
    }

    #[tokio::test]
    async fn test_handle_config_command_get() {
        let tmp_dir = Builder::new()
            .prefix("test_handle_config_command_get")
            .tempdir()
            .unwrap();
        let config_dir = tmp_dir.path().join(".config").join("aic");
        fs::create_dir_all(&config_dir).expect("Failed to create config directory");

        // Set the HOME environment variable to the temporary directory
        env::set_var("HOME", tmp_dir.path());

        // Set current directory to test directory
        env::set_current_dir(tmp_dir.path()).expect("Failed to change directory");

        // Initialize a git repository to have a proper .git boundary
        Command::new("git")
            .args(["init"])
            .output()
            .expect("Failed to init git repo");

        let mut config = Config::default();
        // Test getting a default key
        let result = handle_config_command(
            &mut config,
            &ConfigCommands::Get {
                key: "system_prompt".to_string(),
            },
        )
        .await;
        assert!(result.is_ok());

        // Test getting a non-existent key
        let result = handle_config_command(
            &mut config,
            &ConfigCommands::Get {
                key: "non_existent".to_string(),
            },
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_config_command_set() {
        let tmp_dir = Builder::new()
            .prefix("test_handle_config_command_set")
            .tempdir()
            .unwrap();
        let config_dir = tmp_dir.path().join(".config").join("aic");
        fs::create_dir_all(&config_dir).expect("Failed to create config directory");

        // Set the HOME environment variable to the temporary directory
        env::set_var("HOME", tmp_dir.path());

        // Set current directory to test directory
        env::set_current_dir(tmp_dir.path()).expect("Failed to change directory");

        // Initialize a git repository to have a proper .git boundary
        Command::new("git")
            .args(["init"])
            .output()
            .expect("Failed to init git repo");

        let mut config = Config::default();
        // Test setting a value
        let result = handle_config_command(
            &mut config,
            &ConfigCommands::Set {
                key: "model".to_string(),
                value: Some("test_model".to_string()),
            },
        )
        .await;
        assert!(result.is_ok());

        // Verify the value was set
        let config = Config::load().unwrap();
        assert_eq!(config.get("model"), Some(&"test_model".to_string()));

        // Test unsetting a value
        let mut config = Config::default();
        let result = handle_config_command(
            &mut config,
            &ConfigCommands::Set {
                key: "model".to_string(),
                value: None,
            },
        )
        .await;
        assert!(result.is_ok());

        // Verify the value was unset
        let config = Config::load().unwrap();
        assert_eq!(config.get("model"), None);
    }

    #[tokio::test]
    async fn test_handle_config_command_setup() {
        let tmp_dir = Builder::new()
            .prefix("test_handle_config_command_setup")
            .tempdir()
            .unwrap();
        let config_dir = tmp_dir.path().join(".config").join("aic");
        fs::create_dir_all(&config_dir).expect("Failed to create config directory");

        // Set the HOME environment variable to the temporary directory
        env::set_var("HOME", tmp_dir.path());

        // Set current directory to test directory
        env::set_current_dir(tmp_dir.path()).expect("Failed to change directory");

        // Initialize a git repository to have a proper .git boundary
        Command::new("git")
            .args(["init"])
            .output()
            .expect("Failed to init git repo");

        // Test setting multiple values
        let mut config = Config::default();
        let result = handle_config_command(
            &mut config,
            &ConfigCommands::Setup {
                api_token: Some("test_token".to_string()),
                api_base_url: Some("https://test.api".to_string()),
                model: Some("test-model".to_string()),
                system_prompt: Some("test system prompt".to_string()),
                user_prompt: Some("test user prompt".to_string()),
            },
        )
        .await;
        assert!(result.is_ok());

        // Verify the values were set
        let config = Config::load().unwrap();
        assert_eq!(config.get("api_token"), Some(&"test_token".to_string()));
        assert_eq!(
            config.get("api_base_url"),
            Some(&"https://test.api".to_string())
        );
        assert_eq!(config.get("model"), Some(&"test-model".to_string()));
        assert_eq!(
            config.get("system_prompt"),
            Some(&"test system prompt".to_string())
        );
        assert_eq!(
            config.get("user_prompt"),
            Some(&"test user prompt".to_string())
        );

        // Test setup with no values (should not error)
        let mut config = Config::default();
        let result = handle_config_command(
            &mut config,
            &ConfigCommands::Setup {
                api_token: None,
                api_base_url: None,
                model: None,
                system_prompt: None,
                user_prompt: None,
            },
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_config_command_list() {
        let tmp_dir = Builder::new()
            .prefix("test_handle_config_command_list")
            .tempdir()
            .unwrap();
        let config_dir = tmp_dir.path().join(".config").join("aic");
        fs::create_dir_all(&config_dir).expect("Failed to create config directory");

        // Set the HOME environment variable to the temporary directory
        env::set_var("HOME", tmp_dir.path());

        // Set current directory to test directory
        env::set_current_dir(tmp_dir.path()).expect("Failed to change directory");

        // Initialize a git repository to have a proper .git boundary
        Command::new("git")
            .args(["init"])
            .output()
            .expect("Failed to init git repo");

        // Create a test config with some values
        let mut config = Config::default();
        config.set("model", Some("test_model".to_string())).unwrap();
        config.save().unwrap();

        // Test listing configuration
        let result = handle_config_command(&mut config, &ConfigCommands::List).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_handle_config_command_show() {
        let tmp_dir = Builder::new()
            .prefix("test_handle_config_show")
            .tempdir()
            .unwrap();

        // Create a home directory with a global config
        let home_dir = tmp_dir.path().join("home");
        let config_dir = home_dir.join(".config").join("aic");
        fs::create_dir_all(&config_dir).expect("Failed to create config directory");

        // Create a project directory with a project config
        let project_dir = tmp_dir.path().join("project");
        fs::create_dir_all(&project_dir).expect("Failed to create project directory");

        // Set HOME to our test directory
        env::set_var("HOME", &home_dir);

        // Create a global config
        let global_config = Config {
            api_token: Some("global-token".to_string()),
            api_base_url: Some("https://global-api.com".to_string()),
            model: Some("global-model".to_string()),
            models: vec!["global-model".to_string()],
            system_prompt: Some("global system prompt".to_string()),
            user_prompt: Some("global user prompt".to_string()),
        };

        let global_config_path = config_dir.join("config.toml");
        let toml_string = toml::to_string_pretty(&global_config).unwrap();
        let mut file = File::create(&global_config_path).unwrap();
        file.write_all(toml_string.as_bytes()).unwrap();

        // Create a project config
        let project_config = Config {
            api_token: None,
            api_base_url: None,
            model: Some("project-model".to_string()),
            models: vec!["project-model".to_string()],
            system_prompt: Some("project system prompt".to_string()),
            user_prompt: None,
        };

        let project_config_path = project_dir.join(".aic.toml");
        let toml_string = toml::to_string_pretty(&project_config).unwrap();
        let mut file = File::create(&project_config_path).unwrap();
        file.write_all(toml_string.as_bytes()).unwrap();

        // Create .git directory in the project to make it a git repo root
        let git_dir = project_dir.join(".git");
        fs::create_dir_all(&git_dir).expect("Failed to create .git directory");

        // Set current directory to project
        env::set_current_dir(&project_dir).expect("Failed to change directory");

        // Test the show command - we can only verify it executes without errors
        // Actual output would need to be captured and verified in a more complex test
        let mut config = Config::default();
        let result = handle_config_command(&mut config, &ConfigCommands::Show).await;
        assert!(result.is_ok());
    }
}
