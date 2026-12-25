use super::error::SessionError;
use super::record::{SESSION_SCHEMA_VERSION, Session, SessionRecord, now_ms};
use super::store::StoreError;
use super::store::{JSONL_EXTENSION, JsonlStore, set_permissions, split_complete_lines};
use crate::context::AgentMessage;
use crate::session::dir::pwd_key;
use llm::{ReasoningEffort, Usage};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

fn normalize(pwd: PathBuf) -> Result<PathBuf, SessionError> {
    let dir = pwd.clone();
    super::dir::normalize_pwd(pwd)
        .map_err(|source| SessionError::Store(StoreError::CreateDir { dir, source }))
}

/// Filesystem-backed, append-only sessions.
pub struct SessionManager {
    root: PathBuf,
}

impl SessionManager {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn file_path(&self, key: &str, name: &str) -> PathBuf {
        self.root
            .join(key)
            .join(format!("{name}.{JSONL_EXTENSION}"))
    }

    /// Create a new session and write its header record immediately.
    ///
    /// Directories are created only here, so constructing the manager does
    /// not touch the filesystem. `parent` records the session this one was
    /// derived from (e.g. after a `/summarize-new`); `None` for a fresh start.
    pub async fn create(
        &self,
        pwd: impl Into<PathBuf>,
        provider: impl Into<String>,
        model: impl Into<String>,
        thinking_level: ReasoningEffort,
        parent: Option<String>,
    ) -> Result<Session, SessionError> {
        self.create_named(pwd, provider, model, thinking_level, parent, None)
            .await
    }

    /// Like [`create`](Self::create), with a name from the start.
    pub(crate) async fn create_named(
        &self,
        pwd: impl Into<PathBuf>,
        provider: impl Into<String>,
        model: impl Into<String>,
        thinking_level: ReasoningEffort,
        parent: Option<String>,
        name: Option<String>,
    ) -> Result<Session, SessionError> {
        let pwd = normalize(pwd.into())?;
        let key = pwd_key(&pwd);
        let session = Session::new(pwd, provider, model, thinking_level, parent, name);
        validate_session_id(&session.id)?;
        let path = self.file_path(&key, &session.id);
        // `file_path` always builds `root/key/name.jsonl`, so parent is
        // the key directory.
        let dir = match path.parent() {
            Some(dir) => dir.to_path_buf(),
            None => unreachable!("file_path always builds root/key/name.jsonl"),
        };

        // Builds the root as well as the key directory, so both have to be
        // narrowed afterwards rather than before.
        tokio::fs::create_dir_all(&dir).await.map_err(|source| {
            SessionError::Store(StoreError::CreateDir {
                dir: dir.clone(),
                source,
            })
        })?;
        set_permissions(&self.root, true).await?;
        set_permissions(&dir, true).await?;

        let header =
            session
                .header_record()
                .to_jsonl()
                .map_err(|source| SessionError::Serialize {
                    path: path.clone(),
                    source,
                })?;
        JsonlStore::create(&path, &header).await?;

        Ok(session)
    }

    pub async fn append_message(
        &self,
        session_id: &str,
        pwd: &Path,
        message: &AgentMessage,
    ) -> Result<(), SessionError> {
        let record = SessionRecord::Message {
            message: message.clone(),
            timestamp_ms: now_ms(),
        };
        self.append_record(session_id, pwd, &record).await
    }

    pub async fn append_usage(
        &self,
        session_id: &str,
        pwd: &Path,
        usage: &Usage,
    ) -> Result<(), SessionError> {
        let record = SessionRecord::Usage {
            usage: usage.clone(),
            timestamp_ms: now_ms(),
        };
        self.append_record(session_id, pwd, &record).await
    }

    pub async fn get_session(&self, session_id: &str, pwd: &Path) -> Result<Session, SessionError> {
        validate_session_id(session_id)?;
        let normalized = normalize(pwd.to_path_buf())?;
        let path = self.file_path(&pwd_key(&normalized), session_id);
        let content = JsonlStore::read(&path).await?;

        let mut lines = split_complete_lines(&content);

        let first_line =
            lines
                .next()
                .map(|(line, _)| line)
                .ok_or_else(|| SessionError::InvalidHeader {
                    path: path.clone(),
                    reason: "file is empty".into(),
                })?;
        let mut session = parse_header(first_line, &path, session_id, &normalized)?;

        let capacity = content
            .bytes()
            .filter(|b| *b == b'\n')
            .count()
            .saturating_sub(1);
        session.messages.reserve(capacity);

        for (line, complete) in lines {
            if !complete {
                continue;
            }
            let record =
                SessionRecord::parse(line).map_err(|err| SessionError::MalformedRecord {
                    path: path.clone(),
                    reason: err.to_string(),
                })?;
            if matches!(&record, SessionRecord::Session { .. }) {
                return Err(SessionError::MalformedRecord {
                    path: path.clone(),
                    reason: "unexpected session header inside file".into(),
                });
            }
            session.record(record);
        }

        Ok(session)
    }

    /// The most recently written session for `pwd`, or `None` when the
    /// directory has no saved session yet.
    pub async fn latest_session(&self, pwd: &Path) -> Result<Option<Session>, SessionError> {
        let normalized = normalize(pwd.to_path_buf())?;
        let dir = self.root.join(pwd_key(&normalized));
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(SessionError::Store(StoreError::ReadDir {
                    path: dir,
                    source,
                }));
            }
        };

        let mut latest: Option<(SystemTime, String)> = None;
        loop {
            let entry = entries.next_entry().await.map_err(|source| {
                SessionError::Store(StoreError::ReadDir {
                    path: dir.clone(),
                    source,
                })
            })?;
            let Some(entry) = entry else { break };
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some(JSONL_EXTENSION) {
                continue;
            }
            // A hand-placed or legacy file whose stem is not a valid id cannot
            // be loaded, so it must not shadow a session that can be.
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };

            if validate_session_id(id).is_err() {
                continue;
            }

            let metadata = entry.metadata().await.map_err(|source| {
                SessionError::Store(StoreError::Metadata {
                    path: path.clone(),
                    source,
                })
            })?;

            let modified = metadata.modified().map_err(|source| {
                SessionError::Store(StoreError::Metadata {
                    path: path.clone(),
                    source,
                })
            })?;

            // Ties break on the id so equally recent files still order
            // deterministically instead of following `read_dir` order.
            let is_newer = match &latest {
                Some((latest_modified, latest_id)) => {
                    (modified, id) > (*latest_modified, latest_id.as_str())
                }
                None => true,
            };
            if is_newer {
                latest = Some((modified, id.to_owned()));
            }
        }

        match latest {
            Some((_, id)) => self.get_session(&id, &normalized).await.map(Some),
            None => Ok(None),
        }
    }

    /// Create a new session whose messages are `messages[..up_to]`. The new
    /// session's `parent` is `source.id` and its usage starts empty; model
    /// identity and working directory are inherited from the source.
    ///
    /// `messages` is supplied by the caller rather than read from
    /// `source.messages`, because the persisted session record's message vec
    /// is empty for freshly started sessions — the live conversation lives in
    /// the agent's context. `up_to` must be a valid index into `messages`
    /// (including `messages.len()`).
    ///
    /// This is the persistence half of a fork: the caller is responsible for
    /// swapping the agent's in-memory state to match the returned session.
    pub async fn fork(
        &self,
        source: &Session,
        messages: &[AgentMessage],
        up_to: usize,
    ) -> Result<Session, SessionError> {
        if up_to > messages.len() {
            return Err(SessionError::MalformedRecord {
                path: PathBuf::from(&source.id),
                reason: format!(
                    "fork index {up_to} exceeds source message count {}",
                    messages.len()
                ),
            });
        }
        let mut session = self
            .create(
                source.pwd.clone(),
                source.provider.clone(),
                source.model.clone(),
                source.thinking_level,
                Some(source.id.clone()),
            )
            .await?;
        for message in &messages[..up_to] {
            self.append_message(&session.id, &session.pwd, message)
                .await?;
        }
        // `create` returns a session with an empty messages vec; populate it
        // from the prefix so the caller gets a complete snapshot.
        session.messages = messages[..up_to].to_vec();
        Ok(session)
    }

    /// Persist an updated model identity by rewriting the session
    /// header record. The session's messages and usage records are
    /// untouched.
    pub async fn update_header_model(&self, session: &Session) -> Result<(), SessionError> {
        let key = pwd_key(&session.pwd);
        let path = self.file_path(&key, &session.id);
        let header =
            session
                .header_record()
                .to_jsonl()
                .map_err(|source| SessionError::Serialize {
                    path: path.clone(),
                    source,
                })?;
        JsonlStore::rewrite_first_line(&path, &header).await?;
        Ok(())
    }

    /// Rename the session by rewriting the session header record
    /// with the new name.
    pub async fn rename_session(&self, session: &Session) -> Result<(), SessionError> {
        let key = pwd_key(&session.pwd);
        let path = self.file_path(&key, &session.id);
        let header =
            session
                .header_record()
                .to_jsonl()
                .map_err(|source| SessionError::Serialize {
                    path: path.clone(),
                    source,
                })?;
        JsonlStore::rewrite_first_line(&path, &header).await?;
        Ok(())
    }

    async fn append_record(
        &self,
        session_id: &str,
        pwd: &Path,
        record: &SessionRecord,
    ) -> Result<(), SessionError> {
        validate_session_id(session_id)?;
        let key = pwd_key(pwd);
        let path = self.file_path(&key, session_id);
        let line = record
            .to_jsonl()
            .map_err(|source| SessionError::Serialize {
                path: path.clone(),
                source,
            })?;
        Ok(JsonlStore::append(&path, &line).await?)
    }
}

fn validate_session_id(id: &str) -> Result<(), SessionError> {
    let valid = !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(SessionError::MalformedRecord {
            path: PathBuf::from(id),
            reason: "session id must be 1-64 ascii alphanumerics or dashes".into(),
        })
    }
}

/// Parse the first JSONL line as a session header and validate it matches the
/// expected id and pwd. Returns a ready-to-use [`Session`] with an empty
/// messages vec.
fn parse_header(
    line: &str,
    path: &Path,
    expected_id: &str,
    normalized_pwd: &Path,
) -> Result<Session, SessionError> {
    let record = SessionRecord::parse(line).map_err(|err| SessionError::InvalidHeader {
        path: path.to_path_buf(),
        reason: err.to_string(),
    })?;

    let SessionRecord::Session {
        id,
        version,
        pwd,
        provider,
        model,
        thinking_level,
        created_at_ms,
        updated_at_ms,
        parent,
        name,
    } = record
    else {
        return Err(SessionError::InvalidHeader {
            path: path.to_path_buf(),
            reason: "first record is not a session header".into(),
        });
    };

    if version > SESSION_SCHEMA_VERSION {
        return Err(SessionError::UnsupportedVersion {
            version,
            supported: SESSION_SCHEMA_VERSION,
            path: path.to_path_buf(),
        });
    }
    if id != expected_id {
        return Err(SessionError::InvalidHeader {
            path: path.to_path_buf(),
            reason: format!("header id {id:?} does not match requested id {expected_id:?}"),
        });
    }
    if normalize(pwd.clone())? != normalized_pwd {
        return Err(SessionError::InvalidHeader {
            path: path.to_path_buf(),
            reason: format!(
                "header pwd {:?} does not match requested pwd {:?}",
                pwd.display(),
                normalized_pwd.display()
            ),
        });
    }

    Ok(Session {
        id,
        version,
        pwd,
        provider,
        model,
        thinking_level,
        messages: Vec::new(),
        usage: Usage::default(),
        created_at_ms,
        updated_at_ms: updated_at_ms.max(created_at_ms),
        parent,
        name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::AgentMessage;
    use llm::LlmResponse;

    fn temp_root(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("alan-session-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp root");
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    fn usage(input: u64, output: u64) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            ..Usage::default()
        }
    }

    async fn make_session(
        manager: &SessionManager,
        pwd: &Path,
        provider: &str,
        model: &str,
    ) -> Session {
        manager
            .create(
                pwd.to_path_buf(),
                provider.to_owned(),
                model.to_owned(),
                ReasoningEffort::None,
                None,
            )
            .await
            .expect("create session")
    }

    async fn append_user(manager: &SessionManager, session: &Session, text: &str) {
        manager
            .append_message(
                &session.id,
                &session.pwd,
                &AgentMessage::User {
                    text: text.to_owned(),
                    images: Vec::new(),
                },
            )
            .await
            .expect("append user message")
    }

    async fn append_assistant(manager: &SessionManager, session: &Session) {
        manager
            .append_message(
                &session.id,
                &session.pwd,
                &AgentMessage::Assistant(LlmResponse {
                    content: Vec::new(),
                    stop_reason: llm::StopReason::Stop,
                    usage: None,
                    model: None,
                    reasoning: None,
                    reasoning_details: Vec::new(),
                    output_items: Vec::new(),
                }),
            )
            .await
            .expect("append assistant message");
    }

    /// Convenience: build a session with a couple of user turns so fork tests
    /// have a non-trivial history to slice. Reloaded so the returned session
    /// carries the full message list (`create` returns an empty one).
    async fn seeded_session(manager: &SessionManager, pwd: &Path) -> Session {
        let session = make_session(manager, pwd, "o", "m").await;
        append_user(manager, &session, "first").await;
        append_assistant(manager, &session).await;
        append_user(manager, &session, "second").await;
        manager
            .get_session(&session.id, &session.pwd)
            .await
            .expect("reload seeded session")
    }

    fn session_file(root: &Path, pwd: &str, id: &str) -> PathBuf {
        root.join(pwd_key(Path::new(pwd)))
            .join(format!("{id}.{JSONL_EXTENSION}"))
    }

    #[tokio::test]
    async fn create_writes_single_header_file_under_pwd_dir() {
        let root = temp_root("create");
        let manager = SessionManager::new(&root);

        let session = manager
            .create(
                "/tmp/project",
                "openrouter",
                "test-model",
                ReasoningEffort::None,
                None,
            )
            .await
            .expect("create session");

        let pwd_dir = root.join(pwd_key(Path::new("/tmp/project")));
        assert!(pwd_dir.is_dir(), "pwd-specific directory exists");
        let entries: Vec<_> = std::fs::read_dir(&pwd_dir).expect("read pwd dir").collect();
        assert_eq!(entries.len(), 1, "exactly one file after create");

        let content = std::fs::read_to_string(session_file(&root, "/tmp/project", &session.id))
            .expect("read session file");
        let first = content.lines().next().expect("header line");
        let record: SessionRecord = serde_json::from_str(first).expect("valid header json");
        assert!(matches!(record, SessionRecord::Session { .. }));
        cleanup(&root);
    }

    /// The root is created on demand, so the first session on a machine that
    /// has never run one starts without it.
    #[tokio::test]
    async fn create_makes_a_missing_root() {
        let root =
            std::env::temp_dir().join(format!("alan-session-fresh-{}", uuid::Uuid::new_v4()));
        assert!(!root.exists(), "root must not exist yet");
        let manager = SessionManager::new(&root);

        manager
            .create(
                "/tmp/project",
                "openrouter",
                "test-model",
                ReasoningEffort::None,
                None,
            )
            .await
            .expect("create session without a pre-existing root");

        assert!(root.is_dir(), "create built the root");
        // Narrowing it is the reason the call exists, so a root built here
        // has to end up as private as one that already existed.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&root)
                .expect("root metadata")
                .permissions();
            assert_eq!(mode.mode() & 0o777, 0o700, "root mode");
        }
        cleanup(&root);
    }

    #[tokio::test]
    async fn different_pwds_use_different_directories() {
        let root = temp_root("pwds");
        let manager = SessionManager::new(&root);

        manager
            .create("/tmp/a", "openrouter", "m", ReasoningEffort::None, None)
            .await
            .expect("create a");
        manager
            .create("/tmp/b", "openrouter", "m", ReasoningEffort::None, None)
            .await
            .expect("create b");

        assert_ne!(pwd_key(Path::new("/tmp/a")), pwd_key(Path::new("/tmp/b")));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        cleanup(&root);
    }

    #[tokio::test]
    async fn append_and_load_roundtrip() {
        let root = temp_root("roundtrip");
        let manager = SessionManager::new(&root);

        let session = manager
            .create(
                "/tmp/project",
                "openrouter",
                "test-model",
                ReasoningEffort::High,
                None,
            )
            .await
            .expect("create");

        manager
            .append_message(&session.id, &session.pwd, &AgentMessage::user("hello"))
            .await
            .expect("append user");
        manager
            .append_message(&session.id, &session.pwd, &AgentMessage::user("second"))
            .await
            .expect("append second");
        manager
            .append_usage(&session.id, &session.pwd, &usage(10, 5))
            .await
            .expect("usage 1");
        manager
            .append_usage(&session.id, &session.pwd, &usage(25, 8))
            .await
            .expect("usage 2");

        let loaded = manager
            .get_session(&session.id, Path::new("/tmp/project"))
            .await
            .expect("load");

        assert_eq!(loaded.id, session.id);
        assert_eq!(loaded.version, SESSION_SCHEMA_VERSION);
        assert_eq!(loaded.pwd, session.pwd);
        assert_eq!(loaded.provider, "openrouter");
        assert_eq!(loaded.model, "test-model");
        assert_eq!(loaded.thinking_level, ReasoningEffort::High);
        assert_eq!(loaded.created_at_ms, session.created_at_ms);
        assert_eq!(
            loaded.messages,
            vec![AgentMessage::user("hello"), AgentMessage::user("second")]
        );
        assert_eq!(loaded.usage, usage(25, 8));
        cleanup(&root);
    }

    #[tokio::test]
    async fn usage_snapshots_replace_not_sum() {
        let root = temp_root("usage");
        let manager = SessionManager::new(&root);
        let session = manager
            .create("/tmp/p", "o", "m", ReasoningEffort::None, None)
            .await
            .expect("create");

        manager
            .append_usage(&session.id, &session.pwd, &usage(10, 5))
            .await
            .expect("usage 1");
        manager
            .append_usage(&session.id, &session.pwd, &usage(20, 7))
            .await
            .expect("usage 2");

        let loaded = manager
            .get_session(&session.id, Path::new("/tmp/p"))
            .await
            .expect("load");
        assert_eq!(loaded.usage, usage(20, 7));
        cleanup(&root);
    }

    #[tokio::test]
    async fn truncated_final_line_tolerated_malformed_complete_line_rejected() {
        let root = temp_root("truncated");
        let manager = SessionManager::new(&root);
        let session = manager
            .create("/tmp/p", "o", "m", ReasoningEffort::None, None)
            .await
            .expect("create");
        let path = session_file(&root, "/tmp/p", &session.id);

        // Truncated final append (no trailing newline) is tolerated.
        let mut content = std::fs::read_to_string(&path).unwrap();
        content.push_str(
            r#"{"type":"message","message":{"kind":"user","content":"ok"},"timestamp_ms":1}"#,
        );
        content.push('\n');
        content.push_str(r#"{"type":"message","message":{"kind":"user""#);
        std::fs::write(&path, &content).unwrap();

        let loaded = manager
            .get_session(&session.id, Path::new("/tmp/p"))
            .await
            .expect("truncated tail tolerated");
        assert_eq!(loaded.messages.len(), 1);

        // A malformed complete line is an error, even at the end.
        content.push_str("\nthis is not json\n");
        std::fs::write(&path, &content).unwrap();

        let err = manager
            .get_session(&session.id, Path::new("/tmp/p"))
            .await
            .expect_err("malformed complete line rejected");
        assert!(matches!(err, SessionError::MalformedRecord { .. }));
        cleanup(&root);
    }

    #[tokio::test]
    async fn wrong_pwd_or_id_does_not_load() {
        let root = temp_root("cross");
        let manager = SessionManager::new(&root);
        let session = manager
            .create("/tmp/p", "o", "m", ReasoningEffort::None, None)
            .await
            .expect("create");

        let err = manager
            .get_session(&session.id, Path::new("/tmp/other"))
            .await
            .expect_err("wrong pwd must not load");
        assert!(matches!(err, SessionError::Store(StoreError::NotFound(_))));

        let err = manager
            .get_session("not-a-real-id", Path::new("/tmp/p"))
            .await
            .expect_err("wrong id must not load");
        assert!(matches!(err, SessionError::Store(StoreError::NotFound(_))));
        cleanup(&root);
    }

    #[tokio::test]
    async fn second_create_with_same_id_cannot_overwrite() {
        let root = temp_root("overwrite");
        let manager = SessionManager::new(&root);
        let pwd = "/tmp/p";

        let session = manager
            .create(pwd, "o", "m", ReasoningEffort::None, None)
            .await
            .expect("first create");
        let before = std::fs::read_to_string(session_file(&root, pwd, &session.id)).unwrap();

        // Simulate a second create racing onto the same id: the exclusive
        // file creation must refuse rather than truncate the existing file.
        let mut collision = Session::new(pwd, "o", "m", ReasoningEffort::None, None, None);
        collision.id = session.id.clone();
        collision.created_at_ms = 123_456;
        collision.updated_at_ms = 123_456;
        let err = manager
            .write_session_file_for_test(&collision)
            .await
            .expect_err("collision refused");
        assert!(matches!(
            err,
            SessionError::Store(StoreError::AlreadyExists(_))
        ));

        let after = std::fs::read_to_string(session_file(&root, pwd, &session.id)).unwrap();
        assert_eq!(before, after, "existing session untouched");
        cleanup(&root);
    }

    #[tokio::test]
    async fn load_validates_header_id_and_schema_and_pwd() {
        let root = temp_root("header");
        let manager = SessionManager::new(&root);
        let pwd = "/tmp/p";
        let session = manager
            .create(pwd, "o", "m", ReasoningEffort::None, None)
            .await
            .expect("create");
        let path = session_file(&root, pwd, &session.id);

        // Wrong schema version.
        let content = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            content.replace(r#""version":2,"#, r#""version":99,"#),
        )
        .unwrap();
        let err = manager
            .get_session(&session.id, Path::new(pwd))
            .await
            .expect_err("unsupported version rejected");
        assert!(matches!(err, SessionError::UnsupportedVersion { .. }));

        // Mismatched header id (fresh file).
        let session = manager
            .create(pwd, "o", "m", ReasoningEffort::None, None)
            .await
            .expect("create");
        let path = session_file(&root, pwd, &session.id);
        let content = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, content.replace(&session.id, "other-id")).unwrap();
        let err = manager
            .get_session(&session.id, Path::new(pwd))
            .await
            .expect_err("mismatched header id rejected");
        assert!(matches!(err, SessionError::InvalidHeader { .. }));

        // Mismatched header pwd / cross-directory load (fresh file).
        let session = manager
            .create(pwd, "o", "m", ReasoningEffort::None, None)
            .await
            .expect("create");
        let path = session_file(&root, pwd, &session.id);
        let content = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, content.replace(pwd, "/elsewhere")).unwrap();
        let err = manager
            .get_session(&session.id, Path::new(pwd))
            .await
            .expect_err("mismatched header pwd rejected");
        assert!(matches!(err, SessionError::InvalidHeader { .. }));
        cleanup(&root);
    }

    #[tokio::test]
    async fn append_to_missing_session_fails() {
        let root = temp_root("missing-append");
        let manager = SessionManager::new(&root);
        let session = Session::new("/tmp/p", "o", "m", ReasoningEffort::None, None, None);

        let err = manager
            .append_message(&session.id, &session.pwd, &AgentMessage::user("hi"))
            .await
            .expect_err("append without create fails");
        assert!(matches!(err, SessionError::Store(StoreError::NotFound(_))));
        cleanup(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_permissions_are_restrictive() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("perms");
        let manager = SessionManager::new(&root);
        let session = manager
            .create("/tmp/p", "o", "m", ReasoningEffort::None, None)
            .await
            .expect("create");

        let pwd_dir = root.join(pwd_key(Path::new("/tmp/p")));
        let dir_mode = std::fs::metadata(&pwd_dir).unwrap().permissions().mode();
        let file_mode = std::fs::metadata(session_file(&root, "/tmp/p", &session.id))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700, "directory mode");
        assert_eq!(file_mode & 0o777, 0o600, "session file mode");
        cleanup(&root);
    }

    #[tokio::test]
    async fn update_header_model_rewrites_header_keeps_messages() {
        let root = temp_root("update-header");
        let manager = SessionManager::new(&root);

        let session = manager
            .create(
                "/tmp/project",
                "openrouter",
                "old-model",
                ReasoningEffort::None,
                Some("018e".to_owned()),
            )
            .await
            .expect("create");
        let session_id = session.id.clone();

        manager
            .append_message(&session_id, &session.pwd, &AgentMessage::user("hello"))
            .await
            .expect("append");

        let mut updated = session.clone();
        updated.set_model("new-provider", "new-model", ReasoningEffort::High);
        manager
            .update_header_model(&updated)
            .await
            .expect("update header");

        let loaded = manager.get_session(&session_id, &session.pwd).await;
        let loaded = loaded.expect("load");
        assert_eq!(loaded.model, "new-model");
        assert_eq!(loaded.provider, "new-provider");
        assert_eq!(loaded.thinking_level, ReasoningEffort::High);
        assert_eq!(loaded.messages, vec![AgentMessage::user("hello")]);

        let content = std::fs::read_to_string(session_file(&root, "/tmp/project", &session_id))
            .expect("read file");
        let line_count = content.lines().count();
        assert_eq!(line_count, 2, "file has exactly header + one message line");
        cleanup(&root);
    }

    /// A session created with a parent records it, and reading that session
    /// back round-trips the parent id.
    #[tokio::test]
    async fn create_records_parent_and_it_round_trips() {
        let root = temp_root("parent");
        let manager = SessionManager::new(&root);

        let child = manager
            .create(
                "/tmp/p",
                "o",
                "m",
                ReasoningEffort::None,
                Some("018e".to_owned()),
            )
            .await
            .expect("create");
        assert_eq!(child.parent, Some("018e".to_owned()));

        let loaded = manager
            .get_session(&child.id, Path::new("/tmp/p"))
            .await
            .expect("load");
        assert_eq!(loaded.parent, Some("018e".to_owned()));
        cleanup(&root);
    }

    /// Forking with `up_to == 0` creates an empty child session that still
    /// records the parent and inherits the source's model identity.
    #[tokio::test]
    async fn fork_empty_prefix_records_parent() {
        let root = temp_root("fork-empty");
        let manager = SessionManager::new(&root);
        let source = make_session(&manager, Path::new("/tmp/p"), "o", "m").await;
        append_user(&manager, &source, "hello").await;

        let forked = manager
            .fork(&source, &source.messages, 0)
            .await
            .expect("fork");
        assert_eq!(forked.parent, Some(source.id.clone()));
        assert_eq!(forked.provider, "o");
        assert_eq!(forked.model, "m");
        assert!(forked.messages.is_empty());

        let loaded = manager
            .get_session(&forked.id, Path::new("/tmp/p"))
            .await
            .expect("load forked");
        assert_eq!(loaded.parent, Some(source.id.clone()));
        assert!(loaded.messages.is_empty());
        cleanup(&root);
    }

    /// Forking with `up_to == len` copies the entire history into the child.
    #[tokio::test]
    async fn fork_full_prefix_copies_history() {
        let root = temp_root("fork-full");
        let manager = SessionManager::new(&root);
        let source = seeded_session(&manager, Path::new("/tmp/p")).await;

        let forked = manager
            .fork(&source, &source.messages, source.messages.len())
            .await
            .expect("fork");
        assert_eq!(forked.parent, Some(source.id.clone()));
        assert_eq!(forked.messages.len(), source.messages.len());

        let loaded = manager
            .get_session(&forked.id, Path::new("/tmp/p"))
            .await
            .expect("load forked");
        assert_eq!(loaded.messages.len(), source.messages.len());
        assert_eq!(loaded.usage, Usage::default());
        cleanup(&root);
    }

    /// A fork at an interior index copies only the prefix; the child is
    /// independent of the source going forward.
    #[tokio::test]
    async fn fork_interior_prefix_is_independent() {
        let root = temp_root("fork-interior");
        let manager = SessionManager::new(&root);
        let source = seeded_session(&manager, Path::new("/tmp/p")).await;

        let forked = manager
            .fork(&source, &source.messages, 2)
            .await
            .expect("fork");
        assert_eq!(forked.messages.len(), 2);
        assert_eq!(forked.messages[0], source.messages[0]);
        assert_eq!(forked.messages[1], source.messages[1]);

        // The child's file must not contain the third message.
        let loaded = manager
            .get_session(&forked.id, Path::new("/tmp/p"))
            .await
            .expect("load forked");
        assert_eq!(loaded.messages.len(), 2);

        // Appending to the child must not touch the source.
        append_user(&manager, &loaded, "child-only").await;
        let reloaded_source = manager
            .get_session(&source.id, Path::new("/tmp/p"))
            .await
            .expect("reload source");
        assert_eq!(reloaded_source.messages.len(), 3);
        cleanup(&root);
    }

    /// The message slice is read from the caller's context, not from the
    /// persisted session record: for a freshly started session the record's
    /// message vec is empty and never populated, so forking must not read it.
    #[tokio::test]
    async fn fork_uses_supplied_messages_not_record() {
        let root = temp_root("fork-live");
        let manager = SessionManager::new(&root);
        let source = make_session(&manager, Path::new("/tmp/p"), "o", "m").await;
        append_user(&manager, &source, "first").await;
        append_user(&manager, &source, "second").await;

        // The record's message vec is empty, exactly like a fresh session.
        assert!(source.messages.is_empty());

        // The live context supplies the real history.
        let live = vec![
            AgentMessage::User {
                text: "first".to_owned(),
                images: Vec::new(),
            },
            AgentMessage::User {
                text: "second".to_owned(),
                images: Vec::new(),
            },
        ];

        let forked = manager.fork(&source, &live, 2).await.expect("fork");
        assert_eq!(forked.messages.len(), 2);

        let loaded = manager
            .get_session(&forked.id, Path::new("/tmp/p"))
            .await
            .expect("load forked");
        assert_eq!(loaded.messages.len(), 2);
        cleanup(&root);
    }

    /// An out-of-range index is a hard error rather than a silent truncation.
    #[tokio::test]
    async fn fork_out_of_range_is_error() {
        let root = temp_root("fork-range");
        let manager = SessionManager::new(&root);
        let source = make_session(&manager, Path::new("/tmp/p"), "o", "m").await;
        append_user(&manager, &source, "first").await;

        let err = manager
            .fork(&source, &source.messages, source.messages.len() + 1)
            .await
            .expect_err("should error");
        assert!(
            err.to_string().contains("exceeds source message count"),
            "unexpected error: {err}"
        );
        cleanup(&root);
    }

    /// A session created without a parent records `None`, and it round-trips.
    #[tokio::test]
    async fn create_without_parent_round_trips_none() {
        let root = temp_root("noparent");
        let manager = SessionManager::new(&root);

        let session = manager
            .create("/tmp/p", "o", "m", ReasoningEffort::None, None)
            .await
            .expect("create");
        assert_eq!(session.parent, None);

        let loaded = manager
            .get_session(&session.id, Path::new("/tmp/p"))
            .await
            .expect("load");
        assert_eq!(loaded.parent, None);
        cleanup(&root);
    }

    /// Test-only re-entry into the create path used to verify collision
    /// handling without relying on UUID luck.
    impl SessionManager {
        async fn write_session_file_for_test(&self, session: &Session) -> Result<(), SessionError> {
            let key = pwd_key(&session.pwd);
            let path = self.file_path(&key, &session.id);
            let header =
                session
                    .header_record()
                    .to_jsonl()
                    .map_err(|source| SessionError::Serialize {
                        path: path.clone(),
                        source,
                    })?;
            set_permissions(&self.root, true).await?;
            Ok(JsonlStore::create(&path, &header).await?)
        }
    }

    #[tokio::test]
    async fn latest_session_is_none_without_a_saved_session() {
        let root = temp_root("latest-none");
        let manager = SessionManager::new(&root);
        assert!(
            manager
                .latest_session(Path::new("/tmp/none"))
                .await
                .expect("latest")
                .is_none()
        );
        cleanup(&root);
    }

    /// The most recently written session wins, even when another session
    /// with a later header timestamp exists.
    #[tokio::test]
    async fn latest_session_picks_the_most_recently_written_file() {
        let root = temp_root("latest-write");
        let manager = SessionManager::new(&root);
        let pwd = Path::new("/tmp/latest");
        let older = make_session(&manager, pwd, "o", "m").await;
        let newer = make_session(&manager, pwd, "o", "m").await;
        append_user(&manager, &older, "first").await;
        append_user(&manager, &newer, "second").await;

        // Set mtimes explicitly: two appends in quick succession can land in
        // the same filesystem timestamp tick.
        set_modified(&root, pwd, &older.id, 1_000);
        set_modified(&root, pwd, &newer.id, 2_000);

        let latest = manager
            .latest_session(pwd)
            .await
            .expect("latest")
            .expect("a session");
        assert_eq!(latest.id, newer.id, "expected the most recently written");

        set_modified(&root, pwd, &older.id, 3_000);
        let latest = manager
            .latest_session(pwd)
            .await
            .expect("latest")
            .expect("a session");
        assert_eq!(latest.id, older.id, "expected the most recently written");
        cleanup(&root);
    }

    fn set_modified(root: &Path, pwd: &Path, id: &str, secs: u64) {
        let path = root
            .join(pwd_key(pwd))
            .join(format!("{id}.{JSONL_EXTENSION}"));
        let file = std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("open session file");
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .expect("set mtime");
    }

    #[tokio::test]
    async fn latest_session_ignores_other_directories_and_non_session_files() {
        let root = temp_root("latest-scope");
        let manager = SessionManager::new(&root);
        let pwd = Path::new("/tmp/here");
        let here = make_session(&manager, pwd, "o", "m").await;
        make_session(&manager, Path::new("/tmp/elsewhere"), "o", "m").await;

        let key_dir = root.join(pwd_key(Path::new("/tmp/here")));
        std::fs::write(key_dir.join("notes.txt"), "not a session").expect("write notes");
        std::fs::write(key_dir.join("not_a_valid_id.jsonl"), "{}").expect("write stray jsonl");

        let latest = manager
            .latest_session(pwd)
            .await
            .expect("latest")
            .expect("a session");
        assert_eq!(latest.id, here.id);
        cleanup(&root);
    }

    #[tokio::test]
    async fn latest_session_loads_the_full_history() {
        let root = temp_root("latest-history");
        let manager = SessionManager::new(&root);
        let pwd = Path::new("/tmp/history");
        let session = make_session(&manager, pwd, "o", "m").await;
        append_user(&manager, &session, "first").await;
        append_assistant(&manager, &session).await;

        let latest = manager
            .latest_session(pwd)
            .await
            .expect("latest")
            .expect("a session");
        assert_eq!(latest.messages.len(), 2);
        assert_eq!(latest.provider, "o");
        cleanup(&root);
    }
}
