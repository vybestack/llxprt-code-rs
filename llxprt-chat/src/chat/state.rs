use crate::chat::bindings::Bindings;
use crate::chat::controls::{PickerData, TextEditor};
use crate::chat::reduce_status::StatusState;
use crate::chat::reduce_worktrees::TreeState;
use crate::reader::links::Link;
use crate::reader::view::ViewState;
use crate::reader::Reader;
use crate::terminal::{Collecting, CopyRoute};
use crate::ui::theme::Theme;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrozenBinding {
    pub profile: String,
    pub profile_revision: Option<u64>,
    pub connection: Option<String>,
    pub model: Option<String>,
    pub overrides: serde_json::Value,
}

/// What a chat keeps while it is not on screen. Transcript text is not
/// kept: it is reloaded from the worker.
#[derive(Debug, Clone)]
pub struct ChatSnapshot {
    pub binding: FrozenBinding,
    pub tools: crate::bridge::ToolsPolicy,
    pub editor: TextEditor,
    pub view: ViewState,
    pub queue: Vec<QueuedItem>,
    pub queue_paused: bool,
    pub(crate) prompts: super::navigation::History,
    pub last_prompt: Option<String>,
    pub failed_prompt: Option<String>,
    pub session_id: String,
    pub branch_id: Option<String>,
    pub next_paste_id: u32,
    pub next_queue_id: u64,
}

impl ChatSnapshot {
    pub fn from_chat(chat: &ChatState) -> Self {
        Self {
            binding: chat.binding.clone(),
            tools: chat.tools,
            editor: chat.editor.clone(),
            view: chat.reader.view.clone(),
            queue: chat.queue.clone(),
            queue_paused: chat.queue_paused,
            prompts: chat.prompts.clone(),
            last_prompt: chat.last_prompt.clone(),
            failed_prompt: chat.failed_prompt.clone(),
            session_id: chat.session_id.clone().unwrap_or_default(),
            branch_id: chat.branch_id.clone(),
            next_paste_id: chat.next_paste_id,
            next_queue_id: chat.next_queue_id,
        }
    }

    pub fn restore_into(&self, chat: &mut ChatState) {
        chat.binding = self.binding.clone();
        chat.tools = self.tools;
        chat.editor = self.editor.clone();
        chat.reader = Reader::new(self.view.clone());
        chat.queue = self.queue.clone();
        chat.queue_paused = self.queue_paused;
        chat.prompts = self.prompts.clone();
        chat.last_prompt = self.last_prompt.clone();
        chat.failed_prompt = self.failed_prompt.clone();
        chat.session_id = Some(self.session_id.clone());
        chat.branch_id = self.branch_id.clone();
        chat.next_paste_id = self.next_paste_id;
        chat.next_queue_id = self.next_queue_id;
    }
}

#[derive(Debug, Clone)]
pub struct ChatState {
    pub editor: TextEditor,
    pub reader: Reader,
    pub queue: Vec<QueuedItem>,
    pub queue_paused: bool,
    pub queue_open: bool,
    pub theme_id: String,
    pub error: Option<String>,
    pub(crate) prompts: super::navigation::History,
    pub last_prompt: Option<String>,
    pub failed_prompt: Option<String>,
    pub panel_stack: Vec<PanelFrame>,
    pub picker: PickerData,
    pub picker_generation: u64,
    pub localoauth: bool,
    pub device: super::device::Phase,
    pub authentication_connections: Vec<crate::chat::providers::ConnectionRow>,
    pub palette_query: String,
    pub palette_selected: usize,
    pub palette_page: usize,
    pub session_id: Option<String>,
    pub branch_id: Option<String>,
    pub chat_label: Option<String>,
    /// Per-chat in-process state preserved across switches.
    pub chats: BTreeMap<String, ChatSnapshot>,
    pub pending_switch: Option<String>,
    pub running: Option<RunningTurn>,
    pub live_warnings: Vec<String>,
    pub next_request: u64,
    pub binding: FrozenBinding,
    pub form: Option<crate::chat::controls::Form>,
    pub form_kind: Option<String>,
    pub form_base_revision: u64,
    /// Next paste-block id for this chat's draft.
    pub next_paste_id: u32,
    /// Monotonic counter for queued item ids.
    pub next_queue_id: u64,
    /// Session the running turn belongs to, for drain isolation.
    pub running_session: Option<String>,
    pub quit_pending: bool,
    /// Feedback for the last action, cleared by the next key.
    pub notice: Option<String>,
    /// A paste the terminal is still receiving.
    pub collecting: Option<Collecting>,
    /// Mouse reports replace the terminal's own selection while set.
    pub mouse_capture: bool,
    pub tools: crate::bridge::ToolsPolicy,
    pub tools_supported: Vec<crate::bridge::ToolsPolicy>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningTurn {
    pub tools: crate::bridge::ToolsPolicy,
    pub request_id: String,
    pub prompt: String,
    pub session: Option<String>,
    pub turn: Option<u32>,
    pub attempt: Option<u32>,
    pub cancelling: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueueStatus {
    #[default]
    Waiting,
    Ready,
    Running,
    Paused,
    Checking,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedItem {
    pub id: String,
    /// Expanded prompt bytes, frozen at capture.
    pub text: String,
    pub frozen_profile: String,
    pub binding: FrozenBinding,
    pub session: Option<String>,
    pub branch: Option<String>,
    /// Intended lineage, e.g. `After:<predecessor id>`. Resolved
    /// against the confirmed predecessor at dispatch; never rewritten
    /// by reordering.
    pub lineage: String,
    pub status: QueueStatus,
    pub tools: crate::bridge::ToolsPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelKind {
    Palette,
    Picker(String),
    Confirmation(String),
    Form(String),
    Pastes,
    Recall,
    StatusEditor,
    Worktrees,
    RemovalDryRun,
    /// Confirmation before a link leaves the program; Cancel has focus
    /// until the user moves it.
    OpenLink {
        link: Link,
        open_focused: bool,
    },
    /// Text handed to the terminal unwrapped, for native selection.
    SelectView {
        text: String,
        note: String,
        offset: usize,
    },
}

#[derive(Debug, Clone)]
pub struct PanelFrame {
    pub kind: PanelKind,
    pub saved_focus: String,
    pub saved_caret: usize,
    pub saved_selection: Option<String>,
    pub saved_query: String,
    pub dirty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    RefreshProject,
    StartDeviceLogin {
        generation: u64,
    },
    LoadAuthentication {
        generation: u64,
    },
    CheckAuthentication {
        generation: u64,
        id: String,
        revision: u64,
        kind: String,
    },
    LoadAuthLoginInstructions {
        generation: u64,
        id: String,
        revision: u64,
    },
    DispatchTurn {
        request_id: String,
        prompt: String,
        binding: FrozenBinding,
        session: Option<String>,
        branch: Option<String>,
        tools: crate::bridge::ToolsPolicy,
    },
    CancelTurn {
        request_id: String,
    },
    ShowError(String),
    OpenPicker {
        title: String,
        generation: u64,
    },
    LoadSessions {
        generation: u64,
    },
    /// Read a chat's branch list and its latest page.
    OpenHistory {
        session: String,
    },
    LoadPage(crate::reader::pager::PageRequest),
    OpenLink(Link),
    /// Write `text` to the clipboard route the user chose.
    Copy {
        route: CopyRoute,
        text: String,
        partial: bool,
    },
    SafePaste,
    Suspend,
    Redraw,
    ToggleEmoji,
    Language(String),
    RenameChat {
        session_id: String,
        label: String,
    },
    LoadProviders {
        generation: u64,
    },
    LoadModels {
        generation: u64,
        connection: String,
        revision: u64,
    },
    LoadProfiles {
        generation: u64,
    },
    SaveConnection {
        data: serde_json::Value,
        generation: u64,
    },
    SaveProfile {
        patch: serde_json::Value,
        base_revision: u64,
        apply_locally: bool,
    },
    LoadLayout,
    SaveLayout {
        order: Vec<String>,
        revision: u64,
    },
    LoadWorktrees {
        generation: u64,
    },
    /// Inspect again and compare with the preview. Never removes.
    RecheckWorktree {
        generation: u64,
        preview: Box<crate::worktrees::WorktreeFacts>,
    },
    ClosePanel,
    Activate(String),
    RestoreFocus,
}

#[derive(Debug, Clone)]
pub struct AppState {
    pub bench: crate::workbench::Model,
    pub surface: crate::host::panels::Surface,
    pub(crate) draft_escape: Option<std::time::Instant>,
    pub hide_emoji: bool,
    pub chat: ChatState,
    pub theme: Theme,
    pub themes: Vec<Theme>,
    pub profile: String,
    pub status: StatusState,
    pub trees: TreeState,
    pub bindings: Bindings,
    pub copy_route: CopyRoute,
}

impl Default for ChatState {
    fn default() -> Self {
        Self {
            editor: TextEditor::new(),
            reader: Reader::default(),
            queue: Vec::new(),
            queue_paused: false,
            queue_open: false,
            theme_id: "greenscreen".to_string(),
            error: None,
            prompts: Default::default(),
            last_prompt: None,
            failed_prompt: None,
            panel_stack: Vec::new(),
            picker: PickerData::new("Sessions"),
            picker_generation: 0,
            localoauth: false,
            device: super::device::Phase::Idle,
            authentication_connections: Vec::new(),
            palette_query: String::new(),
            palette_selected: 0,
            palette_page: 1,
            session_id: None,
            branch_id: None,
            chat_label: None,
            chats: BTreeMap::new(),
            pending_switch: None,
            running: None,
            live_warnings: Vec::new(),
            next_request: 1,
            binding: FrozenBinding {
                profile: String::new(),
                profile_revision: None,
                connection: None,
                model: None,
                overrides: serde_json::Value::Null,
            },
            form: None,
            form_kind: None,
            form_base_revision: 0,
            next_paste_id: 1,
            next_queue_id: 1,
            running_session: None,
            quit_pending: false,
            notice: None,
            collecting: None,
            mouse_capture: false,
            tools: crate::bridge::ToolsPolicy::None,
            tools_supported: vec![crate::bridge::ToolsPolicy::None],
        }
    }
}

pub fn display_name<'a>(id: &'a str, label: Option<&'a str>) -> &'a str {
    label.filter(|s| !s.is_empty()).unwrap_or(id)
}
impl AppState {
    pub fn new(themes: Vec<Theme>, profile: impl Into<String>) -> Self {
        let theme = themes
            .first()
            .cloned()
            .unwrap_or_else(crate::ui::theme::greenscreen);
        let profile = profile.into();
        let mut chat = ChatState::default();
        chat.binding.profile = profile.clone();
        Self {
            bench: Default::default(),
            surface: Default::default(),
            draft_escape: None,
            hide_emoji: false,
            chat,
            theme,
            themes,
            profile,
            status: StatusState::default(),
            trees: TreeState::default(),
            bindings: Bindings::default(),
            copy_route: CopyRoute::default(),
        }
    }

    pub fn set_theme(&mut self, id: &str) -> bool {
        if let Some(theme) = self.themes.iter().find(|t| t.id == id).cloned() {
            self.theme = theme;
            self.chat.theme_id = id.to_string();
            true
        } else {
            false
        }
    }

    pub fn theme_map(&self) -> BTreeMap<String, String> {
        self.themes
            .iter()
            .map(|t| (t.id.clone(), t.name.clone()))
            .collect()
    }
}
