//! Global keybinding actions and their key mapping.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GlobalAction {
    Abort,
    Quit,
    Undo,
    KillLineStart,
    KillLineEnd,
    Yank,
    Newline,
    HistorySearch,
    SearchTranscript,
    ToggleTools,
    DeleteWordBackward,
    DeleteWordForward,
    LineStart,
    LineEnd,
    WordLeft,
    WordRight,
    FollowUpSubmit,
    Dequeue,
    CycleVariant,
    ToggleThinking,
    CycleMode,
    ToggleTasks,
    PasteImage,
    FollowLatest,
}

pub(crate) struct ActionSpec {
    pub(crate) action: GlobalAction,
    pub(crate) keys: &'static str,
    pub(crate) description: &'static str,
}

pub(crate) const GLOBAL_ACTIONS: &[ActionSpec] = &[
    ActionSpec {
        action: GlobalAction::Abort,
        keys: "Ctrl+C",
        description: "Abort the run, clear the composer, or quit (press twice)",
    },
    ActionSpec {
        action: GlobalAction::Quit,
        keys: "Ctrl+D",
        description: "Quit",
    },
    ActionSpec {
        action: GlobalAction::Undo,
        keys: "Ctrl+Z",
        description: "Undo the composer edit",
    },
    ActionSpec {
        action: GlobalAction::KillLineStart,
        keys: "Ctrl+U",
        description: "Kill from the cursor to line start",
    },
    ActionSpec {
        action: GlobalAction::KillLineEnd,
        keys: "Ctrl+K",
        description: "Kill from the cursor to line end",
    },
    ActionSpec {
        action: GlobalAction::Yank,
        keys: "Ctrl+Y",
        description: "Yank the last killed text",
    },
    ActionSpec {
        action: GlobalAction::Newline,
        keys: "Ctrl+J",
        description: "Insert a newline",
    },
    ActionSpec {
        action: GlobalAction::HistorySearch,
        keys: "Ctrl+R",
        description: "Search sent prompts backwards",
    },
    ActionSpec {
        action: GlobalAction::SearchTranscript,
        keys: "Ctrl+F",
        description: "Search the transcript (/search <query>)",
    },
    ActionSpec {
        action: GlobalAction::PasteImage,
        keys: "Ctrl+V",
        description: "Paste an image from the clipboard",
    },
    ActionSpec {
        action: GlobalAction::ToggleTools,
        keys: "Ctrl+O",
        description: "Expand/collapse tool output",
    },
    ActionSpec {
        action: GlobalAction::DeleteWordBackward,
        keys: "Ctrl+W / Alt+Backspace",
        description: "Delete the previous word",
    },
    ActionSpec {
        action: GlobalAction::DeleteWordForward,
        keys: "Ctrl+Delete / Alt+Delete / Alt+D",
        description: "Delete the next word",
    },
    ActionSpec {
        action: GlobalAction::LineStart,
        keys: "Ctrl+A / Home",
        description: "Move to line start",
    },
    ActionSpec {
        action: GlobalAction::LineEnd,
        keys: "Ctrl+E / End",
        description: "Move to line end",
    },
    ActionSpec {
        action: GlobalAction::WordLeft,
        keys: "Ctrl+Left / Alt+Left / Alt+B",
        description: "Move back one word",
    },
    ActionSpec {
        action: GlobalAction::WordRight,
        keys: "Ctrl+Right / Alt+Right / Alt+F",
        description: "Move forward one word",
    },
    ActionSpec {
        action: GlobalAction::FollowUpSubmit,
        keys: "Alt+Enter / Ctrl+Q",
        description: "Queue a follow-up for after the active run (Enter steers while active)",
    },
    ActionSpec {
        action: GlobalAction::Dequeue,
        keys: "Alt+Up / Shift+Up",
        description: "Recall the last queued message into the composer",
    },
    ActionSpec {
        action: GlobalAction::CycleVariant,
        keys: "Alt+T",
        description: "Cycle the current model's thinking variant",
    },
    ActionSpec {
        action: GlobalAction::ToggleThinking,
        keys: "Ctrl+T",
        description: "Show or hide model thinking",
    },
    ActionSpec {
        action: GlobalAction::CycleMode,
        keys: "Shift+Tab",
        description: "Cycle approval mode (manual → auto → yolo → plan)",
    },
    ActionSpec {
        action: GlobalAction::ToggleTasks,
        keys: "Ctrl+B",
        description: "Open the live subagent task list",
    },
    ActionSpec {
        action: GlobalAction::FollowLatest,
        keys: "Ctrl+End / Ctrl+Enter",
        description:
            "Jump back to the newest transcript output and follow it (Esc or click the hint)",
    },
];

pub(crate) fn is_altgr(modifiers: KeyModifiers) -> bool {
    modifiers.contains(KeyModifiers::CONTROL) && modifiers.contains(KeyModifiers::ALT)
}

pub(crate) fn is_ctrl_c(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'c'))
}

/// Many terminals, macOS ones above all, send Option+Left/Right/Delete as the
/// readline chords Alt+B/F/D.
pub(crate) fn normalize_word_chord(key: &mut KeyEvent) {
    if key.modifiers != KeyModifiers::ALT {
        return;
    }
    key.code = match key.code {
        KeyCode::Char('b') => KeyCode::Left,
        KeyCode::Char('f') => KeyCode::Right,
        KeyCode::Char('d') => KeyCode::Delete,
        code => code,
    };
}

pub(crate) fn map_global_action(key: &KeyEvent) -> Option<GlobalAction> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if ctrl && alt {
        return None;
    }
    if key.code == KeyCode::BackTab
        || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT))
    {
        return Some(GlobalAction::CycleMode);
    }
    if key.code == KeyCode::Up && key.modifiers.contains(KeyModifiers::SHIFT) {
        return Some(GlobalAction::Dequeue);
    }
    match (ctrl, alt, key.code) {
        (true, false, KeyCode::Char(ch)) => match ch.to_ascii_lowercase() {
            'a' => Some(GlobalAction::LineStart),
            'e' => Some(GlobalAction::LineEnd),
            'c' => Some(GlobalAction::Abort),
            'd' => Some(GlobalAction::Quit),
            'z' => Some(GlobalAction::Undo),
            'u' => Some(GlobalAction::KillLineStart),
            'k' => Some(GlobalAction::KillLineEnd),
            'y' => Some(GlobalAction::Yank),
            'j' => Some(GlobalAction::Newline),
            'r' => Some(GlobalAction::HistorySearch),
            'f' => Some(GlobalAction::SearchTranscript),
            'v' => Some(GlobalAction::PasteImage),
            'o' => Some(GlobalAction::ToggleTools),
            't' => Some(GlobalAction::ToggleThinking),
            'b' => Some(GlobalAction::ToggleTasks),
            'w' => Some(GlobalAction::DeleteWordBackward),
            'q' => Some(GlobalAction::FollowUpSubmit),
            _ => None,
        },
        (true, false, KeyCode::Delete) => Some(GlobalAction::DeleteWordForward),
        (true, false, KeyCode::Left) => Some(GlobalAction::WordLeft),
        (true, false, KeyCode::Right) => Some(GlobalAction::WordRight),
        (true, false, KeyCode::End) => Some(GlobalAction::FollowLatest),
        (true, false, KeyCode::Up) => Some(GlobalAction::Dequeue),
        (false, true, KeyCode::Backspace) => Some(GlobalAction::DeleteWordBackward),
        (false, true, KeyCode::Delete) => Some(GlobalAction::DeleteWordForward),
        (false, true, KeyCode::Left) => Some(GlobalAction::WordLeft),
        (false, true, KeyCode::Right) => Some(GlobalAction::WordRight),
        (false, true, KeyCode::Up) => Some(GlobalAction::Dequeue),
        (false, true, KeyCode::Enter) => Some(GlobalAction::FollowUpSubmit),
        (false, true, KeyCode::Char(ch)) if ch.eq_ignore_ascii_case(&'t') => {
            Some(GlobalAction::CycleVariant)
        }
        _ => None,
    }
}
