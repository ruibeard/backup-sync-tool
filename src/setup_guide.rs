//! First-run setup guide. While this computer is not paired, both UIs show
//! only this (plus the footer): a heading and two numbered steps, each with
//! its own button. Same words and same layout rules on Windows and macOS.

pub const HEADING: &str = "Set up backup";

/// Top-down layout of the guide block, in points (macOS) / pixels (Windows).
pub mod layout {
    /// App icon, top-left of the block; the heading sits beside it.
    pub const ICON: f64 = 56.0;
    pub const HEAD_X: f64 = 72.0;
    pub const HEAD_H: f64 = 30.0;
    pub const HEAD_Y: f64 = (ICON - HEAD_H) / 2.0;
    pub const LINE_H: f64 = 18.0;
    /// Top of each step.
    pub const STEP_Y: [f64; 2] = [88.0, 204.0];
    /// Numbered circle at the left of each step.
    pub const CIRCLE: f64 = 28.0;
    /// Step text starts here.
    pub const TEXT_X: f64 = 44.0;
    pub const TITLE_Y: f64 = 4.0;
    pub const TITLE_H: f64 = 20.0;
    /// The one short line under a title (folder path or "waiting").
    pub const LINE_Y: f64 = 28.0;
    pub const BTN_GAP: f64 = 10.0;
    pub const BTN_W: f64 = 170.0;
    pub const BTN_H: f64 = 32.0;
    /// Whole block: step 2 with its line and button.
    pub const HEIGHT: f64 = STEP_Y[1] + LINE_Y + LINE_H + BTN_GAP + BTN_H;

    /// Where a step's button goes: under its line, or under its title.
    pub fn button_y(has_line: bool) -> f64 {
        if has_line {
            LINE_Y + LINE_H + BTN_GAP
        } else {
            TITLE_Y + TITLE_H + BTN_GAP
        }
    }

    /// Block top inside an area: centred, never above `min_top`.
    pub fn block_top(area_h: f64, min_top: f64) -> f64 {
        ((area_h - HEIGHT) / 2.0).floor().max(min_top)
    }
}

/// What a step's button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepAction {
    /// Open the folder picker. Choosing a folder then shows the QR code.
    ChooseFolder,
    /// Start pairing, or bring the open QR window to the front.
    ShowQr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepButton {
    pub label: &'static str,
    /// The one thing to do next: blue, Return presses it. Else grey.
    pub primary: bool,
    pub action: StepAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupStep {
    /// A done step shows a tick instead of its number.
    pub done: bool,
    /// The step to do now. A step not yet reached is dimmed.
    pub current: bool,
    pub title: &'static str,
    /// One short muted line under the title; empty when none.
    pub note: &'static str,
    /// The chosen folder, under the title; empty when none.
    pub path: String,
    pub button: Option<StepButton>,
}

impl SetupStep {
    /// True when a line (note or path) sits under the title.
    pub fn has_line(&self) -> bool {
        !self.note.is_empty() || !self.path.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupGuide {
    pub steps: [SetupStep; 2],
}

const QR_WAITING: &str = "Waiting for approval…";

/// What the guide says for this state. Few words: a title, the folder or
/// "waiting" when there is one, and a button.
///
/// `xd_customer` is `Some` on Windows when the folder is the XD Software
/// backups folder found on this PC.
/// `pairing` is true while a QR code is up, waiting for approval.
pub fn setup_guide(
    watch_folder: &str,
    folder_ok: bool,
    xd_customer: Option<&str>,
    pairing: bool,
) -> SetupGuide {
    let choose = if folder_ok {
        StepButton {
            label: "Change Folder…",
            primary: false,
            action: StepAction::ChooseFolder,
        }
    } else {
        StepButton {
            label: "Choose Folder…",
            primary: true,
            action: StepAction::ChooseFolder,
        }
    };
    let qr = folder_ok.then_some(StepButton {
        label: "Show QR Code",
        primary: true,
        action: StepAction::ShowQr,
    });
    SetupGuide {
        steps: [
            SetupStep {
                done: folder_ok,
                current: !folder_ok,
                title: if folder_ok && xd_customer.is_some() {
                    "XD Software folder found"
                } else {
                    "Choose a folder"
                },
                note: "",
                path: if folder_ok {
                    watch_folder.trim().to_string()
                } else {
                    String::new()
                },
                button: Some(choose),
            },
            SetupStep {
                done: false,
                current: folder_ok,
                title: "Scan the QR code",
                note: if pairing { QR_WAITING } else { "" },
                path: String::new(),
                button: qr,
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_folder_asks_for_one_first() {
        let g = setup_guide("", false, None, false);
        assert!(g.steps[0].current && !g.steps[0].done);
        assert!(!g.steps[0].has_line());
        let b = g.steps[0].button.unwrap();
        assert_eq!((b.label, b.primary, b.action), ("Choose Folder…", true, StepAction::ChooseFolder));
        // The QR step is not reached yet: dimmed, no button.
        assert!(!g.steps[1].current);
        assert!(g.steps[1].button.is_none());
    }

    #[test]
    fn chosen_folder_moves_to_the_qr_step() {
        let g = setup_guide(" /Users/me/Work ", true, None, false);
        assert!(g.steps[0].done && !g.steps[0].current);
        assert_eq!(g.steps[0].path, "/Users/me/Work");
        let change = g.steps[0].button.unwrap();
        assert_eq!((change.label, change.primary), ("Change Folder…", false));
        assert!(g.steps[1].current && !g.steps[1].has_line());
        let qr = g.steps[1].button.unwrap();
        assert_eq!((qr.label, qr.primary, qr.action), ("Show QR Code", true, StepAction::ShowQr));
    }

    #[test]
    fn xd_folder_says_it_was_found() {
        let g = setup_guide(r"C:\XDSoftware\backups", true, Some("Cafe Lda"), false);
        assert_eq!(g.steps[0].title, "XD Software folder found");
        assert_eq!(g.steps[0].path, r"C:\XDSoftware\backups");
    }

    #[test]
    fn pairing_waits_and_keeps_the_qr_button() {
        let g = setup_guide("/x", true, None, true);
        assert_eq!(g.steps[1].note, QR_WAITING);
        // The QR window can be behind: the button brings it back.
        assert_eq!(g.steps[1].button.unwrap().action, StepAction::ShowQr);
        // The folder can still be changed; the open request carries on.
        assert_eq!(g.steps[0].button.unwrap().label, "Change Folder…");
    }

    #[test]
    fn buttons_never_overlap_the_next_step() {
        use layout::*;
        let step1_end = STEP_Y[0] + button_y(true) + BTN_H;
        assert!(step1_end + 16.0 <= STEP_Y[1], "{step1_end}");
        assert_eq!(HEIGHT, STEP_Y[1] + button_y(true) + BTN_H);
    }
}
