use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// ANSI SGR reset sequence.
pub const ANSI_RESET: &str = "\x1b[0m";

/// Dedicated ANSI colour reserved exclusively for inter-agent communication server output
/// (bright cyan). This colour is NEVER assigned to any agent.
pub const COMMS_ANSI_COLOR: &str = "\x1b[96m";

/// ANSI colour palette assigned to individual agents.
///
/// Strictly disjoint from [`COMMS_ANSI_COLOR`] (contains no cyan / bright-cyan SGR codes).
pub const AGENT_ANSI_COLORS: &[&str] = &[
    "\x1b[32m", // green
    "\x1b[33m", // yellow
    "\x1b[35m", // magenta
    "\x1b[34m", // blue
    "\x1b[92m", // bright green
    "\x1b[93m", // bright yellow
    "\x1b[95m", // bright magenta
    "\x1b[94m", // bright blue
    "\x1b[31m", // red
    "\x1b[91m", // bright red
];

/// Logical source of a console log line, used to select a consistent colour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogSource {
    /// Inter-agent communication server messages.
    Comms,
    /// Output and status lines belonging to an individual named agent.
    Agent(String),
    /// Host orchestrator status lines not specific to a single agent.
    Orchestrator,
}

/// Determines whether ANSI console colours should be enabled based on environment variables
/// (`NO_COLOR`, `CLICOLOR_FORCE`, `FORCE_COLOR`, `CLICOLOR`) and whether stderr is a terminal.
pub fn should_use_color_with_env<F>(stderr_is_tty: bool, lookup_env: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    if lookup_env("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    for force_var in ["CLICOLOR_FORCE", "FORCE_COLOR"] {
        if let Some(v) = lookup_env(force_var) {
            let trimmed = v.trim();
            if !trimmed.is_empty() && trimmed != "0" {
                return true;
            }
        }
    }
    if lookup_env("CLICOLOR").as_deref().map(str::trim) == Some("0") {
        return false;
    }
    stderr_is_tty
}

/// Determines whether ANSI console colours should be enabled for the current process's `stderr`.
pub fn should_use_color() -> bool {
    should_use_color_with_env(io::stderr().is_terminal(), |k| std::env::var(k).ok())
}

/// Assigns deterministic, distinct ANSI colours to each individual agent while reserving
/// [`COMMS_ANSI_COLOR`] exclusively for inter-agent comms output.
#[derive(Debug, Default)]
pub struct ConsoleColorRegistry {
    agent_colors: BTreeMap<String, &'static str>,
    next_agent_index: usize,
}

impl ConsoleColorRegistry {
    /// Creates an empty colour registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the reserved ANSI colour code for comms output.
    pub fn comms_color(&self) -> &'static str {
        COMMS_ANSI_COLOR
    }

    /// Returns a stable ANSI colour code for `agent_name`, assigning the next unused colour from
    /// [`AGENT_ANSI_COLORS`] on first encounter. Never returns [`COMMS_ANSI_COLOR`].
    pub fn color_for_agent(&mut self, agent_name: &str) -> &'static str {
        if let Some(&color) = self.agent_colors.get(agent_name) {
            return color;
        }
        let color = AGENT_ANSI_COLORS[self.next_agent_index % AGENT_ANSI_COLORS.len()];
        self.next_agent_index += 1;
        self.agent_colors.insert(agent_name.to_string(), color);
        color
    }

    /// Returns the ANSI colour code for `source`, or `None` for uncoloured orchestrator lines.
    pub fn color_for_source(&mut self, source: &LogSource) -> Option<&'static str> {
        match source {
            LogSource::Comms => Some(self.comms_color()),
            LogSource::Agent(name) => Some(self.color_for_agent(name)),
            LogSource::Orchestrator => None,
        }
    }
}

/// Classifies an untagged log line into a [`LogSource`] based on its standard `[...]` prefix.
pub fn classify_log_line(line: &str) -> LogSource {
    let trimmed = line.trim_start();
    if trimmed.starts_with("[comms ") || trimmed.starts_with("[comms]") {
        return LogSource::Comms;
    }
    if let Some(rest) = trimmed.strip_prefix("[ai swarm:") {
        if let Some(close_idx) = rest.find(']') {
            let name = rest[..close_idx].trim();
            if !name.is_empty() {
                return LogSource::Agent(name.to_string());
            }
        }
    }
    if trimmed.starts_with("[ai agent]") {
        return LogSource::Agent("agent".to_string());
    }
    if trimmed.starts_with("[ai review]") {
        return LogSource::Agent("review".to_string());
    }
    LogSource::Orchestrator
}

struct ConsoleLoggerInner {
    console: Box<dyn Write + Send>,
    file: Option<Box<dyn Write + Send>>,
    color_enabled: bool,
    registry: ConsoleColorRegistry,
}

impl ConsoleLoggerInner {
    fn write_line_with_source(&mut self, raw_line: &str, explicit_source: Option<&LogSource>) -> io::Result<()> {
        if let Some(file) = &mut self.file {
            file.write_all(raw_line.as_bytes())?;
            file.flush()?;
        }

        let (body, newline) = if let Some(stripped) = raw_line.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = raw_line.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (raw_line, "")
        };

        if !self.color_enabled || body.is_empty() {
            self.console.write_all(raw_line.as_bytes())?;
            return self.console.flush();
        }

        let detected;
        let source = match explicit_source {
            Some(src) => src,
            None => {
                detected = classify_log_line(body);
                &detected
            }
        };

        if let Some(color) = self.registry.color_for_source(source) {
            self.console.write_all(color.as_bytes())?;
            self.console.write_all(body.as_bytes())?;
            self.console.write_all(ANSI_RESET.as_bytes())?;
            self.console.write_all(newline.as_bytes())?;
        } else {
            self.console.write_all(raw_line.as_bytes())?;
        }
        self.console.flush()
    }
}

/// Thread-safe console + optional plain-text log-file writer that colours comms and each
/// individual agent distinctly on the console while keeping log files ANSI-free.
#[derive(Clone)]
pub struct ConsoleLogger {
    inner: Arc<Mutex<ConsoleLoggerInner>>,
    explicit_source: Option<LogSource>,
    line_buf: Vec<u8>,
}

impl ConsoleLogger {
    /// Creates a logger writing coloured output to `stderr` (when `color_enabled` is `true`) and
    /// plain text to `log_file` (when `Some`).
    pub fn new(log_file: Option<&Path>, color_enabled: bool) -> Result<Self> {
        let file: Option<Box<dyn Write + Send>> = match log_file {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() {
                        fs::create_dir_all(parent).with_context(|| {
                            format!("failed to create log directory '{}'", parent.display())
                        })?;
                    }
                }
                let f = fs::File::create(path).with_context(|| {
                    format!("failed to create agent log file '{}'", path.display())
                })?;
                Some(Box::new(f))
            }
            None => None,
        };
        Ok(Self::with_sinks(Box::new(io::stderr()), file, color_enabled))
    }

    /// Creates a logger backed by custom `console` and optional plain-text `file` sinks (useful in tests).
    pub fn with_sinks(
        console: Box<dyn Write + Send>,
        file: Option<Box<dyn Write + Send>>,
        color_enabled: bool,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ConsoleLoggerInner {
                console,
                file,
                color_enabled,
                registry: ConsoleColorRegistry::new(),
            })),
            explicit_source: None,
            line_buf: Vec::new(),
        }
    }

    /// Returns a cloned writer sharing the same colour registry and sinks, explicitly tagged with
    /// `source` so every line (including multi-line indented bodies) receives that source's colour.
    pub fn writer_for_source(&self, source: LogSource) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            explicit_source: Some(source),
            line_buf: Vec::new(),
        }
    }

    fn drain_complete_lines(&mut self) -> io::Result<()> {
        while let Some(pos) = self.line_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = self.line_buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.write_line_with_source(&line, self.explicit_source.as_ref())?;
        }
        Ok(())
    }

    fn flush_partial(&mut self) -> io::Result<()> {
        self.drain_complete_lines()?;
        if !self.line_buf.is_empty() {
            let line_bytes = std::mem::take(&mut self.line_buf);
            let line = String::from_utf8_lossy(&line_bytes);
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.write_line_with_source(&line, self.explicit_source.as_ref())?;
        }
        Ok(())
    }
}

impl Write for ConsoleLogger {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.line_buf.extend_from_slice(buf);
        self.drain_complete_lines()?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_partial()
    }
}

impl Drop for ConsoleLogger {
    fn drop(&mut self) {
        let _ = self.flush_partial();
    }
}
