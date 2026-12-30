//! 预览与 LaTeX 插件共用编译的产物：插件的编译命令已经写出过 PDF 时，预览运行同一个命令并显示
//! 那份 PDF，不在缓存目录中另外编译。

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use winc_config::plugin::CommandOutput;
use winc_editor::DocumentId;
use winc_editor::latex::Job;

use crate::app::App;
use crate::app::plugins::background::Destination;
use crate::app::plugins::{PluginCommand, PluginTarget};
use crate::app::terminal::TermTab;
use crate::app::terminal::run::{RunEntry, run_working_directory};

/// 插件的编译命令。
pub(in crate::app) struct Shared {
    /// 所属插件的标识。
    pub plugin: String,
    pub job: Job,
    /// 插件是否正在编译或监视这个主文件，此时预览只读取产物。
    pub busy: bool,
}

/// `command` 是否是用 `latexmk` 在后台编译并打开 PDF 的命令，可以不经用户操作运行。
fn builds_pdf(command: &PluginCommand) -> bool {
    let declared = &command.command;
    let pdf = matches!(&declared.output, CommandOutput::Open { path } if path.ends_with(".pdf"));
    pdf && declared.run.command == "latexmk"
        && !declared.shell
        && !declared.terminal
        && declared.confirm.is_none()
        && command.inputs.is_empty()
        && command.secret_settings.is_empty()
}

impl App {
    /// 是否有插件提供编译 PDF 的命令。
    pub(super) fn latex_plugin(&self) -> bool {
        self.plugin_commands().iter().any(builds_pdf)
    }

    /// 返回插件编译主文件 `root` 的命令，没有这样的插件时为 `None`。
    pub(in crate::app) fn latex_shared(&mut self, root: &Path) -> Option<Shared> {
        let command = (self.plugin_commands().iter())
            .find(|command| builds_pdf(command))?
            .clone();
        let target = PluginTarget::File(root);
        let (entry, background) =
            (self.prepare_plugin_run(&command, target, &BTreeMap::new(), false)).ok()?;
        let background = background?;
        let Destination::Open { base, relative } = background.destination else {
            return None;
        };
        let pdf = base.join(relative);
        let dir = run_working_directory(&entry.config, &entry.folder);
        Some(Shared {
            busy: self.latex_plugin_busy(&command.plugin_id, &entry, &dir),
            plugin: command.plugin_id,
            job: Job {
                root: root.to_path_buf(),
                program: background.program?.into(),
                args: entry.config.args.iter().map(OsString::from).collect(),
                env: entry.config.env,
                dir,
                synctex: pdf.with_extension("synctex.gz"),
                log: pdf.with_extension("log"),
                pdf,
            },
        })
    }

    /// 插件 `plugin` 是否有后台命令在运行，或在终端中对 `entry` 的同一个文件运行着命令。
    fn latex_plugin_busy(&self, plugin: &str, entry: &RunEntry, dir: &Path) -> bool {
        let runs = &self.plugin_runtime.command_runs.running;
        let same = |run: &RunEntry| {
            (run.plugin.as_ref()).is_some_and(|command| command.plugin_id == plugin)
                && run.config.args.last() == entry.config.args.last()
                && run_working_directory(&run.config, &run.folder) == dir
        };
        runs.commands().any(|run| run.plugin == plugin)
            || self.terminal.queued_runs().any(same)
            || (self.terminal.all_tabs().flat_map(TermTab::panes))
                .filter(|tab| tab.ended.is_none())
                .any(|tab| tab.run.as_ref().is_some_and(same))
    }

    /// 插件是否正在编译或监视文档 `id` 的主文件，产物由它更新。
    pub(super) fn latex_followed(&mut self, id: DocumentId) -> bool {
        let root = (self.preview.latex.builds.get(&id)).and_then(|build| build.root.clone());
        root.and_then(|root| self.latex_shared(&root))
            .is_some_and(|shared| shared.busy)
    }

    /// 插件 `plugin` 的命令开始或结束：共用产物的预览停下自己的编译，随后重新读取。
    pub(in crate::app) fn latex_plugin_ran(&mut self, plugin: &str) {
        for build in self.preview.latex.builds.values_mut() {
            if build.shared.as_ref().is_some_and(|(by, _)| by == plugin) {
                if let Some((_, cancel)) = build.running.take() {
                    cancel.cancel();
                }
                build.stale = true;
            }
        }
    }

    /// 磁盘上的 `paths` 变了（`all` 为真时不知道是哪些）：插件更新了产物的预览重新读取。
    pub(in crate::app) fn latex_output_changed(&mut self, paths: &[PathBuf], all: bool) {
        let touched = |pdf: &PathBuf| {
            let log = pdf.with_extension("log");
            all || paths.iter().any(|path| path == pdf || *path == log)
        };
        let changed: Vec<DocumentId> = (self.preview.latex.builds.iter())
            .filter(|(_, build)| build.shared.as_ref().is_some_and(|(_, pdf)| touched(pdf)))
            .map(|(&id, _)| id)
            .collect();
        for id in changed {
            if self.latex_followed(id)
                && let Some(build) = self.preview.latex.builds.get_mut(&id)
            {
                build.stale = true;
                self.request_redraw();
            }
        }
    }
}
