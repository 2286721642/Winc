//! 保存前的步骤调度与结果提示。手动保存和代码操作共用同一个文档队列。

use super::*;

impl FormatState {
    fn manual_save_pending(&self, id: DocumentId) -> bool {
        !self.auto_saves.contains(&id) && self.running.iter().any(|r| r.id == id && r.save)
    }

    pub(super) fn clear_save_actions(&mut self, id: DocumentId) {
        self.auto_saves.remove(&id);
        self.lsp_fix_ran.remove(&id);
        self.code_actions.remove(&id);
    }
}

impl App {
    /// 执行保存时的修复、`codeActionsOnSave` 和格式化，之后保存。
    ///
    /// 先修复，再按确定顺序执行 `codeActionsOnSave`（含整理导入），最后格式化。全部完成或无法执行后再保存。
    pub(in crate::app) fn format_then_save(&mut self, id: DocumentId) {
        // 连续手动保存共用同一队列，避免再次执行有副作用的命令。
        if self.format.manual_save_pending(id) {
            return;
        }
        self.format.clear_save_actions(id);
        if self.on_save(Task::Fix, id) {
            if let Err(e) = self.start(Task::Fix, id, true, None) {
                self.save_step_done(Task::Fix, id, note_for(Task::Fix, e));
            }
        } else {
            self.save_step_done(Task::Fix, id, None);
        }
    }

    /// 处理保存前某一步的结束（完成或未能执行），`note` 为保存后要显示的提示。
    ///
    /// 修复后继续执行 `codeActionsOnSave` 队列和格式化，最后执行保存。
    pub(super) fn save_step_done(&mut self, task: Task, id: DocumentId, note: Option<String>) {
        if let Some(note) = note {
            self.format.notes.push((id, note));
        }
        match task {
            Task::Fix if self.start_save_code_actions(id) => {}
            Task::Fix => self.format_or_save(id),
            Task::Format => self.save_with_notes(id),
        }
    }

    /// 修复和整理导入都已结束：需要格式化时开始格式化，否则保存。
    pub(super) fn format_or_save(&mut self, id: DocumentId) {
        if self.on_save(Task::Format, id) {
            match self.start(Task::Format, id, true, None) {
                Ok(()) => return,
                Err(e) => {
                    if let Some(note) = note_for(Task::Format, e) {
                        self.format.notes.push((id, note));
                    }
                }
            }
        }
        self.save_with_notes(id);
    }

    /// 保存文档 `id`，之后在状态栏提示修复、格式化的结果。
    ///
    /// 保存失败时只提示保存的错误。关闭标签或退出的流程正在等待本次保存时，保存成功后继续关闭，
    /// 保存失败则放弃整个关闭流程（处理方式同直接保存失败）。
    fn save_with_notes(&mut self, id: DocumentId) {
        self.format.lsp_fix_ran.remove(&id);
        // 等待的是哪个文档由提示记着：另一个文档的保存不能取走它。
        let awaited = |prompt: &mut SavePrompt| prompt.dirty.first().is_some_and(|d| d.0 == id);
        let closing = self.format.then_close.take_if(awaited);
        let (notes, others) = std::mem::take(&mut self.format.notes)
            .into_iter()
            .partition::<Vec<_>, _>(|(d, _)| *d == id);
        self.format.notes = others;
        let Some(name) = self.editor.document(id).map(|d| d.name().into_owned()) else {
            self.plugin_command_save_done(id, false);
            return;
        };
        if !self.save_document(id, None) {
            self.plugin_command_save_done(id, false);
            return;
        }
        if !notes.is_empty() {
            let notes: Vec<String> = notes.into_iter().map(|(_, note)| note).collect();
            let notes = notes.join(t!("format-note-separator"));
            self.flash(t!("format-saved-with-notes", name = name, notes = notes));
        }
        self.plugin_command_save_done(id, true);
        if let Some(prompt) = closing {
            self.save_then_close(prompt);
        }
    }
}

/// 保存时已成功应用的修复或格式化。
pub(super) fn save_note(task: Task, tool: &str, count: usize) -> String {
    t!(
        "format-save-note",
        tool = tool,
        task = task.key(),
        count = count
    )
}

/// 返回保存前的修复或格式化没有开始、或失败时，保存后应显示的提示。
///
/// 无法执行（认不出语言、项目没有配置、没装工具）和已取消的情况不提示，返回 `None`。
pub(super) fn note_for(task: Task, error: FormatError) -> Option<String> {
    match error {
        FormatError::Unavailable(_)
        | FormatError::Unset(_)
        | FormatError::NoTool { .. }
        | FormatError::Cancelled => None,
        error => Some(t!(
            "format-save-step-failed",
            task = task.key(),
            error = error.to_string()
        )),
    }
}
