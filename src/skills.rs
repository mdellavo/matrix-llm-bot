use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};
use matrix_sdk::room::Room;
use serde::Deserialize;
use threatflux_anthropic_sdk::Client as Anthropic;
use tracing::{debug, warn};

use crate::classify;
use crate::llm::{self, CompletionRequest};
use crate::message_log::{self, GeneratedReply, LoggedMessage, MessageLogger, PromptRecord};
use crate::throttle::{RATE_LIMITED_REPLY, Throttle};
use crate::tools::{self, ToolClients};
use crate::usage::{COST_LIMIT_REPLY, UsageTracker};

const SKILL_FILE_NAME: &str = "SKILL.md";
const FRONTMATTER_DELIMITER: &str = "---";
const KNOWN_TOOLS: &[&str] =
    &[
    "message_log",
    "message_search",
    "person_history",
    "room_info",
    "current_time",
    "random_choice",
    "urban_dictionary",
    "imdb_lookup",
    "leafly_strain",
    "rotten_tomatoes",
    "weather",
    "web_search",
];
const RESERVED_NAME: &str = "help";
const DEFAULT_MESSAGE_LOG_COUNT: usize = 5;
const MAX_MESSAGE_LOG_COUNT: usize = 20;
/// How many of one person's messages a `person_history` skill reads: enough to see a
/// pattern in, not so many that a chatty person's costs much.
const PERSON_HISTORY_LIMIT: usize = 50;
/// Most matches a `message_search` skill gets to read.
const MESSAGE_SEARCH_LIMIT: usize = 40;
/// Searches per run for a skill with the `web_search` tool.
const SKILL_MAX_SEARCHES: u32 = 2;
/// Covers the reply plus thinking, which counts toward this on current models.
const SKILL_MAX_TOKENS: u32 = 4000;

#[derive(Debug, Deserialize)]
struct SkillFrontmatter {
    name: String,
    description: String,
    #[serde(default)]
    usage: Option<String>,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    args: Vec<ArgSpec>,
}

/// One argument a skill expects in `command.args`, validated at invocation time by
/// `resolve_args`. Declaring `args` at all switches a skill from "pass whatever the
/// classifier extracted straight through" to "validate and default explicitly" — see
/// `execute`.
#[derive(Debug, Clone, Deserialize)]
struct ArgSpec {
    name: String,
    #[serde(rename = "type")]
    kind: ArgType,
    #[serde(default)]
    #[allow(dead_code)] // not surfaced anywhere yet; kept for skill authors' documentation value
    description: Option<String>,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    default: Option<serde_json::Value>,
    #[serde(default)]
    min: Option<f64>,
    #[serde(default)]
    max: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ArgType {
    String,
    Integer,
    Number,
    Boolean,
    /// An array of strings (e.g. `random`'s `choices`). `min`/`max` on an `Array`
    /// argument bound the element *count*, not a numeric value — see `resolve_args`.
    Array,
}

impl ArgType {
    fn label(self) -> &'static str {
        match self {
            ArgType::String => "string",
            ArgType::Integer => "integer",
            ArgType::Number => "number",
            ArgType::Boolean => "boolean",
            ArgType::Array => "array of strings",
        }
    }

    fn matches(self, value: &serde_json::Value) -> bool {
        match self {
            ArgType::String => value.is_string(),
            ArgType::Integer => value.is_i64() || value.is_u64(),
            ArgType::Number => value.is_number(),
            ArgType::Boolean => value.is_boolean(),
            ArgType::Array => value.as_array().is_some_and(|items| items.iter().all(|item| item.is_string())),
        }
    }
}

/// A single loaded command, parsed from a `SKILL.md` file: the metadata shown in
/// `help` (and the status server's `/api/skills`), and the prompt body sent to
/// Claude as the system prompt when the command is invoked.
#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub usage: Option<String>,
    pub tools: Vec<String>,
    pub aliases: Vec<String>,
    pub model: Option<String>,
    args: Vec<ArgSpec>,
    pub prompt: String,
}

impl Skill {
    /// The arguments in `text`, the part of a `!command` after its name.
    pub fn parse_args(&self, text: &str) -> serde_json::Value {
        parse_args(&self.args, text)
    }
}

/// Commands loaded from `skills/<name>/SKILL.md` files, keyed by lowercased name.
///
/// A single skill file with bad frontmatter, an unknown `tools` entry, or a missing
/// `SKILL.md` is skipped with a `tracing::warn!` rather than failing the whole load —
/// one author's mistake in one file shouldn't take down every other working skill or
/// the bot's Matrix connection. The only failures that propagate (matching
/// `Config::validate`'s fail-loud precedent) are I/O errors reading `dir` itself, and
/// two skills — or a skill's alias — sharing a name: an ambiguous dispatch table is
/// worse than refusing to start, since silently picking one means commands would
/// dispatch to a skill the operator didn't necessarily intend, with no visible error
/// at all.
#[derive(Debug)]
pub struct SkillRegistry {
    skills: HashMap<String, Skill>,
    aliases: HashMap<String, String>,
}

impl SkillRegistry {
    pub fn load(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create skills dir at {}", dir.display()))?;

        let mut skills = HashMap::new();

        let entries = std::fs::read_dir(dir)
            .with_context(|| format!("failed to read skills dir at {}", dir.display()))?;

        for entry in entries {
            let entry = entry.with_context(|| format!("failed to read entry in {}", dir.display()))?;
            let path = entry.path();

            if !path.is_dir() {
                continue;
            }

            let skill_file = path.join(SKILL_FILE_NAME);
            if !skill_file.is_file() {
                warn!(dir = %path.display(), "skipping skill dir with no SKILL.md");
                continue;
            }

            let skill = match load_skill_file(&skill_file) {
                Ok(skill) => skill,
                Err(err) => {
                    warn!(?err, file = %skill_file.display(), "skipping invalid skill file");
                    continue;
                }
            };

            let key = skill.name.to_lowercase();
            if let Some(existing) = skills.insert(key, skill) {
                anyhow::bail!(
                    "duplicate skill name {:?} (already loaded from a different directory) — \
                     rename one of them so command dispatch isn't ambiguous",
                    existing.name
                );
            }
        }

        // Second pass: register aliases now that every skill's canonical name is known,
        // so a collision is caught regardless of directory iteration order.
        let mut aliases = HashMap::new();
        for skill in skills.values() {
            for alias in &skill.aliases {
                let key = alias.to_lowercase();
                anyhow::ensure!(
                    !skills.contains_key(&key),
                    "alias {alias:?} on skill {:?} collides with another skill's name",
                    skill.name
                );
                if let Some(owner) = aliases.insert(key, skill.name.to_lowercase())
                    && owner != skill.name.to_lowercase()
                {
                    anyhow::bail!(
                        "alias {alias:?} is used by both {:?} and {:?} — rename one",
                        owner,
                        skill.name
                    );
                }
            }
        }

        Ok(Self { skills, aliases })
    }

    /// Looks up a skill by name or alias, case-insensitively.
    pub fn get(&self, name: &str) -> Option<&Skill> {
        let key = name.to_lowercase();
        self.skills
            .get(&key)
            .or_else(|| self.aliases.get(&key).and_then(|canonical| self.skills.get(canonical)))
    }

    /// All loaded skills, sorted by name — used by the `help` command and the status
    /// server's `/api/skills`.
    pub fn list(&self) -> Vec<&Skill> {
        let mut skills: Vec<&Skill> = self.skills.values().collect();
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        skills
    }
}

/// The loaded skills, which can be reloaded from disk while the bot runs. Readers take
/// the current registry with `current` and keep it for the whole command, so a reload
/// part-way through never swaps a skill out from under one.
pub struct SharedSkills {
    dir: PathBuf,
    current: RwLock<Arc<SkillRegistry>>,
}

impl SharedSkills {
    pub fn load(dir: &Path) -> Result<Self> {
        Ok(Self { dir: dir.to_path_buf(), current: RwLock::new(Arc::new(SkillRegistry::load(dir)?)) })
    }

    pub fn current(&self) -> Arc<SkillRegistry> {
        Arc::clone(&self.current.read().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    /// Reads the skills directory again. On an error, such as two skills with one name,
    /// the skills already loaded stay in place.
    pub fn reload(&self) -> Result<Arc<SkillRegistry>> {
        let registry = Arc::new(SkillRegistry::load(&self.dir)?);
        *self.current.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::clone(&registry);
        Ok(registry)
    }
}

/// Turns the text after a `!command` into the arguments a skill declares, without
/// involving a model. Arguments fill in declaration order, and the last one takes
/// whatever's left, so `!strain blue dream` gives `name` the whole phrase. Text that
/// doesn't fit a declared type is passed through as a string, so `resolve_args`
/// reports it the same way as any other invalid argument.
fn parse_args(specs: &[ArgSpec], text: &str) -> serde_json::Value {
    let mut args = serde_json::Map::new();
    let mut remaining = text.trim();

    for (index, spec) in specs.iter().enumerate() {
        if remaining.is_empty() {
            break;
        }
        let raw = if index + 1 == specs.len() {
            std::mem::take(&mut remaining)
        } else {
            let (first, rest) = remaining.split_once(char::is_whitespace).unwrap_or((remaining, ""));
            remaining = rest.trim_start();
            first
        };
        args.insert(spec.name.clone(), parse_arg(spec.kind, raw));
    }

    serde_json::Value::Object(args)
}

fn parse_arg(kind: ArgType, raw: &str) -> serde_json::Value {
    let as_string = || serde_json::Value::String(raw.to_string());
    match kind {
        ArgType::String => as_string(),
        ArgType::Integer => raw.parse::<i64>().map_or_else(|_| as_string(), serde_json::Value::from),
        ArgType::Number => raw.parse::<f64>().map_or_else(|_| as_string(), serde_json::Value::from),
        ArgType::Boolean => raw.parse::<bool>().map_or_else(|_| as_string(), serde_json::Value::from),
        ArgType::Array => serde_json::Value::from(split_list(raw)),
    }
}

/// Splits a list on commas or " or " when it has them, so multi-word options survive
/// (`pizza, thai food or tacos`), and on whitespace otherwise.
fn split_list(raw: &str) -> Vec<String> {
    let separated = raw.replace(" or ", ",");
    let items: Vec<&str> = if separated.contains(',') {
        separated.split(',').collect()
    } else {
        separated.split_whitespace().collect()
    };
    items.iter().map(|item| item.trim()).filter(|item| !item.is_empty()).map(String::from).collect()
}

fn load_skill_file(path: &Path) -> Result<Skill> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    parse_skill(&raw)
}

/// Parses a `SKILL.md` file's contents: a YAML frontmatter block delimited by `---`
/// lines, followed by the prompt body.
fn parse_skill(raw: &str) -> Result<Skill> {
    let mut lines = raw.lines();

    loop {
        match lines.next() {
            Some(line) if line.trim().is_empty() => continue,
            Some(line) if line.trim() == FRONTMATTER_DELIMITER => break,
            Some(other) => anyhow::bail!("expected `---` to open frontmatter, found {other:?}"),
            None => anyhow::bail!("missing frontmatter delimiter (file is empty or blank)"),
        }
    }

    let mut frontmatter_lines = Vec::new();
    let mut closed = false;
    for line in lines.by_ref() {
        if line.trim() == FRONTMATTER_DELIMITER {
            closed = true;
            break;
        }
        frontmatter_lines.push(line);
    }
    anyhow::ensure!(closed, "unterminated frontmatter (missing closing `---`)");

    let frontmatter: SkillFrontmatter = serde_yaml::from_str(&frontmatter_lines.join("\n"))
        .context("failed to parse frontmatter")?;

    anyhow::ensure!(!frontmatter.name.trim().is_empty(), "skill name must not be empty");
    anyhow::ensure!(
        !frontmatter.name.eq_ignore_ascii_case(RESERVED_NAME),
        "skill name {:?} is reserved for the built-in help command",
        frontmatter.name
    );
    for tool in &frontmatter.tools {
        anyhow::ensure!(
            KNOWN_TOOLS.contains(&tool.as_str()),
            "unknown tool {:?} (known tools: {:?})",
            tool,
            KNOWN_TOOLS
        );
    }
    for alias in &frontmatter.aliases {
        anyhow::ensure!(!alias.trim().is_empty(), "alias must not be empty");
        anyhow::ensure!(
            !alias.eq_ignore_ascii_case(RESERVED_NAME),
            "alias {alias:?} is reserved for the built-in help command"
        );
        anyhow::ensure!(
            !alias.eq_ignore_ascii_case(&frontmatter.name),
            "alias {alias:?} duplicates the skill's own name"
        );
    }

    let mut seen_arg_names = HashSet::new();
    for arg in &frontmatter.args {
        anyhow::ensure!(!arg.name.trim().is_empty(), "argument name must not be empty");
        anyhow::ensure!(seen_arg_names.insert(arg.name.clone()), "duplicate argument name {:?}", arg.name);
        if arg.min.is_some() || arg.max.is_some() {
            anyhow::ensure!(
                matches!(arg.kind, ArgType::Integer | ArgType::Number | ArgType::Array),
                "argument {:?} declares min/max but its type ({}) isn't numeric",
                arg.name,
                arg.kind.label()
            );
        }
        if let (Some(min), Some(max)) = (arg.min, arg.max) {
            anyhow::ensure!(min <= max, "argument {:?} has min ({min}) greater than max ({max})", arg.name);
        }
        if let Some(default) = &arg.default {
            anyhow::ensure!(
                arg.kind.matches(default),
                "argument {:?} default value {default} does not match its declared type ({})",
                arg.name,
                arg.kind.label()
            );
        }
    }

    let prompt: String = lines.collect::<Vec<_>>().join("\n").trim().to_string();
    anyhow::ensure!(!prompt.is_empty(), "skill prompt body must not be empty");

    Ok(Skill {
        name: frontmatter.name,
        description: frontmatter.description,
        usage: frontmatter.usage,
        tools: frontmatter.tools,
        aliases: frontmatter.aliases,
        model: frontmatter.model,
        args: frontmatter.args,
        prompt,
    })
}

/// Validates and defaults `provided` against `specs`, returning a resolved args map on
/// success or a user-facing error message (missing required argument, wrong type, or
/// out-of-range value) on failure.
fn resolve_args(
    specs: &[ArgSpec],
    provided: &serde_json::Value,
) -> std::result::Result<serde_json::Map<String, serde_json::Value>, String> {
    let provided_obj = provided.as_object();
    let mut resolved = serde_json::Map::new();

    for spec in specs {
        let value = provided_obj.and_then(|obj| obj.get(&spec.name));
        match value {
            Some(value) => {
                if !spec.kind.matches(value) {
                    return Err(format!("argument '{}' must be a {}, got {value}", spec.name, spec.kind.label()));
                }
                if spec.kind == ArgType::Array {
                    let len = value.as_array().map(Vec::len).unwrap_or(0) as f64;
                    if let Some(min) = spec.min
                        && len < min
                    {
                        return Err(format!("argument '{}' must have at least {min} item(s)", spec.name));
                    }
                    if let Some(max) = spec.max
                        && len > max
                    {
                        return Err(format!("argument '{}' must have at most {max} item(s)", spec.name));
                    }
                } else if let Some(n) = value.as_f64() {
                    if let Some(min) = spec.min
                        && n < min
                    {
                        return Err(format!("argument '{}' must be at least {min}", spec.name));
                    }
                    if let Some(max) = spec.max
                        && n > max
                    {
                        return Err(format!("argument '{}' must be at most {max}", spec.name));
                    }
                }
                resolved.insert(spec.name.clone(), value.clone());
            }
            None if spec.required => {
                return Err(format!("missing required argument '{}'", spec.name));
            }
            None => {
                if let Some(default) = &spec.default {
                    resolved.insert(spec.name.clone(), default.clone());
                }
            }
        }
    }

    Ok(resolved)
}

/// Runs a skill: sends its prompt as the system prompt to Claude (using `skill.model`
/// if set, else `classify::MODEL`), along with the user's raw message text, validated
/// command arguments, and any context its declared `tools` ask for (recent room
/// history for `message_log`, room name/topic for `room_info`, the current UTC time
/// for `current_time`, or a live lookup for `random_choice`/`urban_dictionary`/
/// `imdb_lookup`/`leafly_strain`/`rotten_tomatoes`/`weather`) — and returns the generated reply.
///
/// Never propagates an error up into the message-send path — on any failure this
/// logs a `tracing::warn!` and returns a friendly fallback string instead, matching
/// how `classify_message` failures are already handled one level up in `on_room_message`.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    anthropic: &Anthropic,
    message_log: &MessageLogger,
    tool_clients: &ToolClients,
    usage_tracker: &UsageTracker,
    rate_limit: &Throttle,
    room: &Room,
    skill: &Skill,
    message_text: &str,
    arg_text: &str,
    bot_name: &str,
    sender: &str,
) -> GeneratedReply {
    // Short-circuits before validating args or building any context — same
    // reasoning as the OMDb-key check below: there's nothing useful to say
    // while over the cost limit or throttled, so don't do the extra work just
    // to discover that.
    if usage_tracker.over_cost_limit() {
        return GeneratedReply::plain(COST_LIMIT_REPLY, &skill.name);
    }
    if rate_limit.remaining().is_some() {
        return GeneratedReply::plain(RATE_LIMITED_REPLY, &skill.name);
    }

    let resolved_args = match resolve_args(&skill.args, &skill.parse_args(arg_text)) {
        Ok(resolved) => resolved,
        Err(message) => return GeneratedReply::plain(format!("Invalid arguments: {message}"), &skill.name),
    };

    let room_id = room.room_id().as_str();
    let mut user_turn = String::new();
    // Images posted with the reply, like a movie's poster.
    let mut illustrations = Vec::new();

    if skill.tools.iter().any(|tool| tool == "message_log") {
        let count = resolved_args
            .get("count")
            .and_then(|value| value.as_u64())
            .map(|count| count as usize)
            .unwrap_or(DEFAULT_MESSAGE_LOG_COUNT)
            .clamp(1, MAX_MESSAGE_LOG_COUNT);

        match message_log.recent(room_id, count) {
            Ok(entries) if entries.is_empty() => {
                user_turn.push_str("Recent messages in this room: (none logged yet)\n\n");
            }
            Ok(entries) => {
                user_turn.push_str(
                    "Recent messages in this room (oldest first; sentiment and any \
                     tagged entities from classification are shown in brackets):\n",
                );
                for entry in &entries {
                    let links = message_log::format_links(&entry.links);
                    user_turn.push_str(&format!("- {}{}: {}{links}\n", entry.display_name(), format_entry_tags(entry), entry.body));
                    if let Some(reply) = message_log::conversational_reply(entry) {
                        user_turn.push_str(&format!("- {bot_name} (the bot): {reply}\n"));
                    }
                }
                user_turn.push('\n');
            }
            Err(err) => {
                warn!(?err, room_id, skill = %skill.name, "failed to read message log for skill");
            }
        }
    }

    if skill.tools.iter().any(|tool| tool == "message_search") {
        let query = resolved_args.get("query").and_then(|value| value.as_str()).unwrap_or_default();
        match message_log.search(room_id, query, MESSAGE_SEARCH_LIMIT) {
            Ok(matches) if matches.is_empty() => {
                user_turn.push_str("No messages in this room's log matched.\n\n");
            }
            Ok(matches) => {
                user_turn.push_str(&format!(
                    "Best matches from this room's full log, oldest first, as `[UTC time] [sender] message`:\n{}\n",
                    message_log::format_transcript(&matches, bot_name)
                ));
            }
            Err(err) => {
                warn!(?err, room_id, skill = %skill.name, "message search failed");
                user_turn.push_str("(The search failed due to a technical error — apologize and don't guess.)\n\n");
            }
        }
    }

    if skill.tools.iter().any(|tool| tool == "person_history") {
        // With no one named, it's the person asking.
        let who = resolved_args.get("user").and_then(|value| value.as_str()).unwrap_or(sender);
        match message_log.by_person(room_id, who, PERSON_HISTORY_LIMIT) {
            // Nothing to read, so there's nothing for Claude to say either.
            Ok(entries) if entries.is_empty() => {
                return GeneratedReply::plain(format!("I haven't seen any messages from {} in this room yet.", message_log::short_name(who)), &skill.name);
            }
            Ok(entries) => {
                let name = entries.last().map(LoggedMessage::display_name).unwrap_or(who);
                user_turn.push_str(&format!(
                    "{name}'s most recent messages in this room, oldest first, as `[UTC time] message [sentiment]` \
                     (⏎ is a line break, and `{{reactions: ...}}` is how people reacted):\n"
                ));
                for entry in &entries {
                    user_turn.push_str(&format!(
                        "[{}] {}{}{}\n",
                        message_log::format_timestamp(entry.origin_server_ts_ms),
                        message_log::single_line(&entry.body),
                        message_log::format_reactions(&entry.reactions),
                        format_entry_tags(entry),
                    ));
                }
                user_turn.push('\n');
            }
            Err(err) => {
                warn!(?err, room_id, skill = %skill.name, "failed to read a person's messages for skill");
                user_turn.push_str("(Their messages couldn't be read due to a technical error. Apologize, and don't guess.)\n\n");
            }
        }
    }

    if skill.tools.iter().any(|tool| tool == "room_info") {
        user_turn.push_str(&format!(
            "Room info: id={room_id}, name={}, topic={}\n\n",
            room.name().as_deref().unwrap_or("(none)"),
            room.topic().as_deref().unwrap_or("(none)"),
        ));
    }

    if skill.tools.iter().any(|tool| tool == "current_time") {
        user_turn.push_str(&format!("Current time (UTC): {}\n\n", chrono::Utc::now().to_rfc3339()));
    }

    // Short-circuits before building any further context or calling Claude at all —
    // same shape as the args-validation short-circuit above — since there's nothing
    // useful to say without a key, and this shouldn't cost an LLM call to discover.
    if skill.tools.iter().any(|tool| tool == "imdb_lookup") && !tool_clients.has_omdb_key() {
        return GeneratedReply::plain(
            "This command requires an OMDb API key that hasn't been configured yet. \
             Ask the bot operator to set `omdb_api_key` in config.toml.",
            &skill.name,
        );
    }

    if skill.tools.iter().any(|tool| tool == "random_choice") {
        let choices: Vec<String> = resolved_args
            .get("choices")
            .and_then(|value| value.as_array())
            .map(|items| items.iter().filter_map(|item| item.as_str().map(String::from)).collect())
            .unwrap_or_default();
        user_turn.push_str(&tools::random_choice_context(&choices));
    }

    if skill.tools.iter().any(|tool| tool == "urban_dictionary") {
        let term = resolved_args.get("term").and_then(|value| value.as_str());
        match tools::urban_dictionary(tool_clients.http(), term).await {
            Ok(context) => user_turn.push_str(&context),
            Err(err) => {
                warn!(?err, room_id, skill = %skill.name, "urban dictionary lookup failed");
                user_turn.push_str(
                    "(Urban Dictionary lookup failed due to a technical error — apologize and don't invent a definition.)\n\n",
                );
            }
        }
    }

    if skill.tools.iter().any(|tool| tool == "imdb_lookup")
        && let Some(title) = resolved_args.get("title").and_then(|value| value.as_str())
    {
        match tools::imdb_lookup(tool_clients.http(), tool_clients.omdb_api_key(), title).await {
            Ok(context) => user_turn.push_str(&context),
            Err(err) => {
                warn!(?err, room_id, skill = %skill.name, "imdb lookup failed");
                user_turn.push_str(
                    "(IMDb lookup failed due to a technical error — apologize and don't invent details.)\n\n",
                );
            }
        }
    }

    if skill.tools.iter().any(|tool| tool == "leafly_strain")
        && let Some(name) = resolved_args.get("name").and_then(|value| value.as_str())
    {
        match tools::leafly_strain(tool_clients.http(), name).await {
            Ok(found) => {
                user_turn.push_str(&found.context);
                if let Some(sheet) = tools::strain_photos(tool_clients.http(), &found).await {
                    illustrations.push(sheet);
                    user_turn.push_str("(Photos of the strain are posted just above your reply, so don't link them.)\n\n");
                }
            }
            Err(err) => {
                warn!(?err, room_id, skill = %skill.name, "leafly lookup failed");
                user_turn.push_str(
                    "(Leafly lookup failed due to a technical error — apologize and don't invent details.)\n\n",
                );
            }
        }
    }

    if skill.tools.iter().any(|tool| tool == "rotten_tomatoes")
        && let Some(title) = resolved_args.get("title").and_then(|value| value.as_str())
    {
        match crate::rotten_tomatoes::lookup(tool_clients.http(), title).await {
            Ok(found) => {
                user_turn.push_str(&found.context);
                illustrations = crate::rotten_tomatoes::pictures(tool_clients.http(), &found).await;
                if !illustrations.is_empty() {
                    user_turn.push_str("(Pictures of the poster and cast are posted just above your reply, so don't link them.)\n\n");
                }
            }
            Err(err) => {
                warn!(?err, room_id, skill = %skill.name, "rotten tomatoes lookup failed");
                user_turn.push_str(
                    "(The Rotten Tomatoes lookup failed due to a technical error. Apologize, and don't invent scores.)\n\n",
                );
            }
        }
    }

    if skill.tools.iter().any(|tool| tool == "weather")
        && let Some(place) = resolved_args.get("place").and_then(|value| value.as_str())
    {
        match crate::weather::lookup(tool_clients.http(), place).await {
            Ok(context) => user_turn.push_str(&context),
            Err(err) => {
                warn!(?err, room_id, skill = %skill.name, "weather lookup failed");
                user_turn.push_str(
                    "(The weather lookup failed due to a technical error. Apologize, and don't guess the weather.)\n\n",
                );
            }
        }
    }

    user_turn.push_str(&format!("Message: {message_text}"));
    if !resolved_args.is_empty() {
        let args_value = serde_json::Value::Object(resolved_args);
        user_turn.push_str(&format!("\nParsed command arguments: {args_value}"));
    }

    let model = skill.model.as_deref().unwrap_or(classify::MODEL);
    let system = skill_system_prompt(&skill.prompt, bot_name);

    let request = CompletionRequest {
        model,
        system: &system,
        user: &user_turn,
        max_tokens: SKILL_MAX_TOKENS,
        web_search_max_uses: skill.tools.iter().any(|tool| tool == "web_search").then_some(SKILL_MAX_SEARCHES),
        label: &skill.name,
        ..Default::default()
    };

    match llm::complete(anthropic, &request, usage_tracker, rate_limit).await {
        Ok(reply) => {
            debug!(
                skill = %skill.name,
                trigger_message = message_text,
                system_prompt = %system,
                user_turn = %user_turn,
                response = %reply,
                "generated skill reply"
            );
            GeneratedReply {
                text: reply,
                prompt: Some(PromptRecord { system: system.clone(), user: user_turn }),
                label: skill.name.clone(),
                image: None,
                illustrations,
            }
        }
        Err(err) => {
            warn!(?err, skill = %skill.name, "skill prompt failed");
            GeneratedReply {
                text: "Sorry, that command failed.".to_string(),
                prompt: Some(PromptRecord { system: system.clone(), user: user_turn }),
                label: skill.name.clone(),
                image: None,
                illustrations: Vec::new(),
            }
        }
    }
}

/// Applies to every skill, so a new skill's reply is short in chat without its prompt
/// having to say so.
const SKILL_LENGTH_NOTE: &str = "Keep the reply short enough to read at a glance in chat: a few sentences, or a \
few short lines for a card. If there's more worth seeing, link to it rather than writing it out.";

/// A skill's prompt, followed by who the bot is, so a command's reply can speak for
/// the bot as well as its chat replies do.
fn skill_system_prompt(prompt: &str, bot_name: &str) -> String {
    format!("{prompt}\n\n{} Your name in this room is {bot_name}.\n\n{SKILL_LENGTH_NOTE}", crate::bot_docs::ABOUT_BOT)
}

/// Formats a logged message's sentiment and any tagged entities (already computed by
/// the classifier) as a trailing `[...]` tag, e.g. `[positive, entities: topic:launch]`
/// — so skills like `vibe`/`topics` can reason about mood or themes across recent
/// messages without a separate tool or LLM call.
fn format_entry_tags(entry: &LoggedMessage) -> String {
    let mut tags = format!("{:?}", entry.analysis.sentiment).to_lowercase();
    if !entry.analysis.entities.is_empty() {
        let entities: Vec<String> = entry
            .analysis
            .entities
            .iter()
            .map(|entity| format!("{}:{}", format!("{:?}", entity.kind).to_lowercase(), entity.value))
            .collect();
        tags.push_str(&format!(", entities: {}", entities.join(", ")));
    }
    format!(" [{tags}]")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is after the unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("matrix-llm-bot-test-{label}-{nanos}"))
    }

    fn write_skill(dir: &Path, name: &str, contents: &str) {
        let skill_dir = dir.join(name);
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join(SKILL_FILE_NAME), contents).unwrap();
    }

    const VALID_SKILL: &str = "---\n\
name: greet\n\
description: Say hello.\n\
usage: \"greet\"\n\
---\n\
Say a friendly hello to the user.\n";

    #[test]
    fn parses_valid_frontmatter_and_body() {
        let skill = parse_skill(VALID_SKILL).expect("should parse");
        assert_eq!(skill.name, "greet");
        assert_eq!(skill.description, "Say hello.");
        assert_eq!(skill.usage.as_deref(), Some("greet"));
        assert!(skill.tools.is_empty());
        assert!(skill.aliases.is_empty());
        assert!(skill.model.is_none());
        assert_eq!(skill.prompt, "Say a friendly hello to the user.");
    }

    #[test]
    fn parses_flow_style_tools_list() {
        let raw = "---\nname: x\ndescription: d\ntools: [message_log]\n---\nbody\n";
        let skill = parse_skill(raw).expect("should parse");
        assert_eq!(skill.tools, vec!["message_log".to_string()]);
    }

    #[test]
    fn parses_new_tool_names() {
        let raw = "---\nname: x\ndescription: d\ntools: [room_info, current_time]\n---\nbody\n";
        let skill = parse_skill(raw).expect("should parse");
        assert_eq!(skill.tools, vec!["room_info".to_string(), "current_time".to_string()]);
    }

    #[test]
    fn handles_crlf_line_endings() {
        let raw = "---\r\nname: x\r\ndescription: d\r\n---\r\nbody\r\n";
        let skill = parse_skill(raw).expect("should parse");
        assert_eq!(skill.name, "x");
        assert_eq!(skill.prompt, "body");
    }

    #[test]
    fn rejects_missing_opening_delimiter() {
        let err = parse_skill("name: x\ndescription: d\n---\nbody\n").unwrap_err();
        assert!(err.to_string().contains("expected `---`"), "{err}");
    }

    #[test]
    fn rejects_unterminated_frontmatter() {
        let err = parse_skill("---\nname: x\ndescription: d\nbody with no closing delimiter\n")
            .unwrap_err();
        assert!(err.to_string().contains("unterminated"), "{err}");
    }

    #[test]
    fn rejects_missing_required_fields() {
        let err = parse_skill("---\nname: x\n---\nbody\n").unwrap_err();
        assert!(err.to_string().contains("failed to parse frontmatter"), "{err}");
    }

    #[test]
    fn rejects_unknown_tool() {
        let raw = "---\nname: x\ndescription: d\ntools:\n  - not_a_real_tool\n---\nbody\n";
        let err = parse_skill(raw).unwrap_err();
        assert!(err.to_string().contains("unknown tool"), "{err}");
    }

    #[test]
    fn rejects_empty_prompt_body() {
        let err = parse_skill("---\nname: x\ndescription: d\n---\n   \n").unwrap_err();
        assert!(err.to_string().contains("prompt body must not be empty"), "{err}");
    }

    #[test]
    fn rejects_reserved_help_name() {
        let raw = "---\nname: HELP\ndescription: d\n---\nbody\n";
        let err = parse_skill(raw).unwrap_err();
        assert!(err.to_string().contains("reserved"), "{err}");
    }

    #[test]
    fn parses_model_override() {
        let raw = "---\nname: x\ndescription: d\nmodel: claude-sonnet-5\n---\nbody\n";
        let skill = parse_skill(raw).expect("should parse");
        assert_eq!(skill.model.as_deref(), Some("claude-sonnet-5"));
    }

    #[test]
    fn parses_aliases() {
        let raw = "---\nname: history\ndescription: d\naliases:\n  - recent\n  - hist\n---\nbody\n";
        let skill = parse_skill(raw).expect("should parse");
        assert_eq!(skill.aliases, vec!["recent".to_string(), "hist".to_string()]);
    }

    #[test]
    fn rejects_alias_matching_own_name() {
        let raw = "---\nname: history\ndescription: d\naliases:\n  - HISTORY\n---\nbody\n";
        let err = parse_skill(raw).unwrap_err();
        assert!(err.to_string().contains("duplicates the skill's own name"), "{err}");
    }

    #[test]
    fn rejects_reserved_alias() {
        let raw = "---\nname: x\ndescription: d\naliases:\n  - help\n---\nbody\n";
        let err = parse_skill(raw).unwrap_err();
        assert!(err.to_string().contains("reserved"), "{err}");
    }

    #[test]
    fn rejects_duplicate_arg_name() {
        let raw = "---\nname: x\ndescription: d\nargs:\n  - name: count\n    type: integer\n  - name: count\n    type: string\n---\nbody\n";
        let err = parse_skill(raw).unwrap_err();
        assert!(err.to_string().contains("duplicate argument name"), "{err}");
    }

    #[test]
    fn rejects_min_max_on_non_numeric_arg() {
        let raw = "---\nname: x\ndescription: d\nargs:\n  - name: q\n    type: string\n    min: 1\n---\nbody\n";
        let err = parse_skill(raw).unwrap_err();
        assert!(err.to_string().contains("isn't numeric"), "{err}");
    }

    #[test]
    fn allows_min_max_on_array_arg() {
        let raw = "---\nname: x\ndescription: d\nargs:\n  - name: choices\n    type: array\n    min: 2\n---\nbody\n";
        parse_skill(raw).expect("min/max should be allowed on an array-typed argument");
    }

    #[test]
    fn array_type_accepts_string_arrays_and_rejects_others() {
        assert!(ArgType::Array.matches(&serde_json::json!(["a", "b"])));
        assert!(ArgType::Array.matches(&serde_json::json!([])), "empty array still type-matches");
        assert!(!ArgType::Array.matches(&serde_json::json!([1, 2])), "non-string elements should not match");
        assert!(!ArgType::Array.matches(&serde_json::json!("not an array")));
    }

    #[test]
    fn rejects_default_type_mismatch() {
        let raw = "---\nname: x\ndescription: d\nargs:\n  - name: count\n    type: integer\n    default: \"five\"\n---\nbody\n";
        let err = parse_skill(raw).unwrap_err();
        assert!(err.to_string().contains("does not match its declared type"), "{err}");
    }

    #[test]
    fn load_skips_invalid_skills_but_keeps_valid_ones() {
        let dir = unique_temp_dir("skills-mixed");
        write_skill(&dir, "greet", VALID_SKILL);
        write_skill(&dir, "broken", "not frontmatter at all\n");
        write_skill(&dir, "help", "---\nname: help\ndescription: d\n---\nbody\n");
        std::fs::create_dir_all(dir.join("no-skill-file")).unwrap();

        let registry = SkillRegistry::load(&dir).expect("load should succeed despite bad entries");
        assert_eq!(registry.list().len(), 1);
        assert!(registry.get("greet").is_some());
        assert!(registry.get("GREET").is_some(), "lookup should be case-insensitive");
        assert!(registry.get("broken").is_none());
        assert!(registry.get("help").is_none(), "help is reserved, not a loadable skill");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_fails_on_duplicate_names() {
        let dir = unique_temp_dir("skills-dupe");
        write_skill(&dir, "one", VALID_SKILL);
        write_skill(&dir, "two", VALID_SKILL); // same `name: greet` inside

        let err = SkillRegistry::load(&dir).unwrap_err();
        assert!(err.to_string().contains("duplicate skill name"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_creates_missing_directory() {
        let dir = unique_temp_dir("skills-missing");
        assert!(!dir.exists());

        let registry = SkillRegistry::load(&dir).expect("load should create the dir");
        assert!(dir.exists());
        assert!(registry.list().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_is_sorted_by_name() {
        let dir = unique_temp_dir("skills-sorted");
        write_skill(&dir, "zzz", "---\nname: zzz\ndescription: d\n---\nbody\n");
        write_skill(&dir, "aaa", "---\nname: aaa\ndescription: d\n---\nbody\n");

        let registry = SkillRegistry::load(&dir).expect("load");
        let names: Vec<&str> = registry.list().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["aaa", "zzz"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_resolves_alias_to_canonical_skill() {
        let dir = unique_temp_dir("skills-alias");
        write_skill(
            &dir,
            "history",
            "---\nname: history\ndescription: d\naliases:\n  - recent\n---\nbody\n",
        );

        let registry = SkillRegistry::load(&dir).expect("load");
        assert!(registry.get("recent").is_some());
        assert!(registry.get("RECENT").is_some(), "alias lookup should be case-insensitive");
        assert_eq!(registry.get("recent").unwrap().name, "history");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_fails_when_alias_collides_with_a_skill_name() {
        let dir = unique_temp_dir("skills-alias-collides-name");
        write_skill(&dir, "a", "---\nname: a\ndescription: d\naliases:\n  - b\n---\nbody\n");
        write_skill(&dir, "b", "---\nname: b\ndescription: d\n---\nbody\n");

        let err = SkillRegistry::load(&dir).unwrap_err();
        assert!(err.to_string().contains("collides with another skill's name"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_fails_when_two_skills_share_an_alias() {
        let dir = unique_temp_dir("skills-alias-collides-alias");
        write_skill(&dir, "a", "---\nname: a\ndescription: d\naliases:\n  - x\n---\nbody\n");
        write_skill(&dir, "b", "---\nname: b\ndescription: d\naliases:\n  - x\n---\nbody\n");

        let err = SkillRegistry::load(&dir).unwrap_err();
        assert!(err.to_string().contains("is used by both"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_args_fills_defaults_and_validates_bounds() {
        let specs = vec![ArgSpec {
            name: "count".to_string(),
            kind: ArgType::Integer,
            description: None,
            required: false,
            default: Some(serde_json::json!(5)),
            min: Some(1.0),
            max: Some(20.0),
        }];

        let resolved = resolve_args(&specs, &serde_json::Value::Null).expect("defaults should apply");
        assert_eq!(resolved.get("count"), Some(&serde_json::json!(5)));

        let resolved = resolve_args(&specs, &serde_json::json!({"count": 10})).expect("valid value");
        assert_eq!(resolved.get("count"), Some(&serde_json::json!(10)));

        let err = resolve_args(&specs, &serde_json::json!({"count": 100})).unwrap_err();
        assert!(err.contains("at most 20"), "{err}");

        let err = resolve_args(&specs, &serde_json::json!({"count": "many"})).unwrap_err();
        assert!(err.contains("must be a integer") || err.contains("must be a"), "{err}");
    }

    #[test]
    fn resolve_args_validates_array_length_bounds() {
        let specs = vec![ArgSpec {
            name: "choices".to_string(),
            kind: ArgType::Array,
            description: None,
            required: true,
            default: None,
            min: Some(2.0),
            max: Some(5.0),
        }];

        let err = resolve_args(&specs, &serde_json::json!({"choices": ["only-one"]})).unwrap_err();
        assert!(err.contains("at least 2"), "{err}");

        let err = resolve_args(&specs, &serde_json::json!({"choices": ["a", "b", "c", "d", "e", "f"]})).unwrap_err();
        assert!(err.contains("at most 5"), "{err}");

        let resolved = resolve_args(&specs, &serde_json::json!({"choices": ["a", "b", "c"]})).expect("in range");
        assert_eq!(resolved.get("choices"), Some(&serde_json::json!(["a", "b", "c"])));
    }

    #[test]
    fn resolve_args_reports_missing_required_argument() {
        let specs = vec![ArgSpec {
            name: "query".to_string(),
            kind: ArgType::String,
            description: None,
            required: true,
            default: None,
            min: None,
            max: None,
        }];

        let err = resolve_args(&specs, &serde_json::Value::Null).unwrap_err();
        assert!(err.contains("missing required argument 'query'"), "{err}");
    }

    /// Regression test for the example skills shipped in the repo's `skills/`
    /// directory — catches a shipped `SKILL.md` silently rotting (e.g. after a
    /// `KNOWN_TOOLS`/`ArgType` rename) without needing a live Anthropic API call.
    #[test]
    fn shipped_example_skills_load_successfully() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
        let registry = SkillRegistry::load(&dir).expect("shipped skills dir should load");

        let history = registry.get("history").expect("history skill should be present");
        assert_eq!(history.name, "history");
        assert!(history.tools.iter().any(|tool| tool == "message_log"));
        assert!(registry.get("recent").is_some(), "history's `recent` alias should resolve");

        let room = registry.get("room").expect("room skill should be present");
        assert!(room.tools.iter().any(|tool| tool == "room_info"));
        assert!(room.tools.iter().any(|tool| tool == "current_time"));

        assert!(registry.get("digest").is_some(), "digest skill should be present");
        assert!(registry.get("summary").is_some(), "digest's `summary` alias should resolve");
        assert!(registry.get("vibe").is_some(), "vibe skill should be present");
        assert!(registry.get("topics").is_some(), "topics skill should be present");
        assert!(registry.get("standup").is_some(), "standup skill should be present");

        let define = registry.get("define").expect("define skill should be present");
        assert_eq!(define.tools, vec!["web_search"]);

        let search = registry.get("search").expect("search skill should be present");
        assert_eq!(search.tools, vec!["message_search"]);

        let random = registry.get("random").expect("random skill should be present");
        assert!(random.tools.iter().any(|tool| tool == "random_choice"));

        let ud = registry.get("ud").expect("ud skill should be present");
        assert!(ud.tools.iter().any(|tool| tool == "urban_dictionary"));
        assert!(registry.get("urban").is_some(), "ud's `urban` alias should resolve");

        let imdb = registry.get("imdb").expect("imdb skill should be present");
        assert!(imdb.tools.iter().any(|tool| tool == "imdb_lookup"));

        let strain = registry.get("strain").expect("strain skill should be present");
        assert!(strain.tools.iter().any(|tool| tool == "leafly_strain"));

        let rt = registry.get("rt").expect("rt skill should be present");
        assert!(rt.tools.iter().any(|tool| tool == "rotten_tomatoes"));
        assert!(registry.get("tomatoes").is_some(), "rt's `tomatoes` alias should resolve");

        let weather = registry.get("weather").expect("weather skill should be present");
        assert_eq!(weather.tools, vec!["weather"]);
        assert!(registry.get("forecast").is_some(), "weather's `forecast` alias should resolve");

        let vibes = registry.get("vibes").expect("vibes skill should be present");
        assert_eq!(vibes.tools, vec!["person_history"]);
        assert!(registry.get("vibecheck").is_some(), "vibes' `vibecheck` alias should resolve");

        assert_eq!(registry.list().len(), 15, "expected all fifteen shipped skills to load");
    }

    fn spec(name: &str, kind: ArgType) -> ArgSpec {
        ArgSpec { name: name.to_string(), kind, description: None, required: false, default: None, min: None, max: None }
    }

    #[test]
    fn parse_args_gives_a_string_argument_the_whole_phrase() {
        let args = parse_args(&[spec("name", ArgType::String)], "  blue dream ");
        assert_eq!(args, serde_json::json!({"name": "blue dream"}));
    }

    #[test]
    fn parse_args_reads_integers_and_leaves_bad_ones_for_resolve_args_to_reject() {
        let specs = [spec("count", ArgType::Integer)];
        assert_eq!(parse_args(&specs, "15"), serde_json::json!({"count": 15}));

        let error = resolve_args(&specs, &parse_args(&specs, "lots")).unwrap_err();
        assert!(error.contains("must be a integer"), "{error}");
    }

    #[test]
    fn parse_args_is_empty_when_no_text_was_given() {
        assert_eq!(parse_args(&[spec("term", ArgType::String)], "   "), serde_json::json!({}));
    }

    #[test]
    fn parse_args_splits_lists_on_commas_and_or_keeping_multi_word_options() {
        let specs = [spec("choices", ArgType::Array)];
        assert_eq!(parse_args(&specs, "thai food, pizza or tacos"), serde_json::json!({"choices": ["thai food", "pizza", "tacos"]}));
        assert_eq!(parse_args(&specs, "red green blue"), serde_json::json!({"choices": ["red", "green", "blue"]}));
    }

    #[test]
    fn parse_args_gives_the_last_argument_the_remainder() {
        let specs = [spec("count", ArgType::Integer), spec("topic", ArgType::String)];
        assert_eq!(parse_args(&specs, "5 the world cup"), serde_json::json!({"count": 5, "topic": "the world cup"}));
    }

    #[test]
    fn skill_prompts_say_who_the_bot_is() {
        let system = skill_system_prompt("You are replying to a Matrix chat command.", "gordy");
        assert!(system.starts_with("You are replying to a Matrix chat command.\n\nAbout you: "), "{system}");
        assert!(system.contains("https://github.com/mdellavo/matrix-llm-bot"), "{system}");
        assert!(system.contains("Your name in this room is gordy."), "{system}");
    }

    #[test]
    fn skill_prompts_ask_for_short_replies() {
        let system = skill_system_prompt("You are replying to a Matrix chat command.", "gordy");
        assert!(system.ends_with(SKILL_LENGTH_NOTE), "{system}");
    }
}
