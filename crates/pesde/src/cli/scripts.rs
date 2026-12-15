use anyhow::Context as _;
use croshet::ShellPipeReader;
use croshet::ShellPipeWriter;
use futures::FutureExt as _;
use pesde::Importer;
use pesde::scripts::hooks::HookRunner;
use pesde::scripts::hooks::RunningHook;
use std::ffi::OsString;
use std::future;
use std::io::BufRead as _;
use std::io::PipeReader;
use std::io::PipeWriter;
use std::io::Read as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::task::JoinHandle;
use tokio::task::spawn_blocking;
use tokio_util::compat::TokioAsyncWriteCompatExt as _;
use tracing::instrument;

pub trait ExecuteScriptHooks {
	fn stdio(&mut self) -> (ShellPipeWriter, ShellPipeWriter, ShellPipeReader) {
		(
			ShellPipeWriter::Stdout,
			ShellPipeWriter::Stderr,
			ShellPipeReader::stdin(),
		)
	}

	fn run(&mut self) -> impl Future<Output = anyhow::Result<()>> {
		future::ready(Ok(()))
	}
}

impl ExecuteScriptHooks for () {}

#[instrument(skip(hooks), level = "debug")]
pub async fn execute_script<H: ExecuteScriptHooks>(
	cwd: PathBuf,
	script: &str,
	hooks: &mut H,
	args: Vec<std::ffi::OsString>,
) -> anyhow::Result<i32> {
	let parsed_script = croshet::parser::parse(script)?;

	let (stdout, stderr, stdin) = hooks.stdio();
	let mut options = croshet::ExecuteOptionsBuilder::new()
		.cwd(cwd)
		.stdout(stdout)
		.stderr(stderr)
		.stdin(stdin)
		.args(args)
		.build()
		.unwrap();
	options.env_vars = std::env::vars_os().collect();

	let (code, stdio_result) = tokio::join!(croshet::execute(parsed_script, options), hooks.run());
	stdio_result?;

	Ok(code)
}

pub async fn execute_script_with_output(
	name: &str,
	cwd: PathBuf,
	script: &str,
	args: Vec<OsString>,
) -> anyhow::Result<Vec<u8>> {
	execute_script_with_input(name, cwd, script, args, std::io::pipe()?.0).await
}

pub async fn execute_script_with_input(
	name: &str,
	cwd: PathBuf,
	script: &str,
	args: Vec<OsString>,
	stdin: PipeReader,
) -> anyhow::Result<Vec<u8>> {
	let mut hooks = OutputScriptHooks {
		name: name.into(),
		stdin: Some(stdin),
		stdout: Vec::new(),
		stdout_task: None,
		stderr_task: None,
	};

	let status = execute_script(cwd, script, &mut hooks, args)
		.await
		.with_context(|| format!("failed to execute {name}"))?;
	if status != 0i32 {
		return Err(anyhow::format_err!(
			"{name} exited with non-zero status code: {status}"
		));
	}

	Ok(hooks.stdout)
}

struct OutputScriptHooks {
	name: String,
	stdin: Option<PipeReader>,
	stdout: Vec<u8>,
	stdout_task: Option<JoinHandle<std::io::Result<Vec<u8>>>>,
	stderr_task: Option<JoinHandle<()>>,
}

impl ExecuteScriptHooks for OutputScriptHooks {
	fn stdio(
		&mut self,
	) -> (
		croshet::ShellPipeWriter,
		croshet::ShellPipeWriter,
		croshet::ShellPipeReader,
	) {
		let (mut stdout_reader, stdout_writer) = std::io::pipe().unwrap();
		let (stderr_reader, stderr_writer) = std::io::pipe().unwrap();
		let stdin_reader = self.stdin.take().unwrap();

		self.stdout_task = Some(spawn_blocking(move || {
			let mut bytes = Vec::new();
			stdout_reader.read_to_end(&mut bytes).map(|_| bytes)
		}));

		let name = self.name.clone();
		self.stderr_task = Some(spawn_blocking(move || {
			let stderr_reader = std::io::BufReader::new(stderr_reader);
			for line in stderr_reader.lines() {
				match line {
					Ok(line) => {
						tracing::error!("[{name}]: {line}");
					}
					Err(e) => {
						tracing::error!("ERROR IN READING STDERR OF {name}: {e}");
					}
				}
			}
		}));

		(
			croshet::ShellPipeWriter::OsPipe(stdout_writer),
			croshet::ShellPipeWriter::OsPipe(stderr_writer),
			croshet::ShellPipeReader::OsPipe(stdin_reader),
		)
	}

	async fn run(&mut self) -> anyhow::Result<()> {
		let (stdout, stderr) = tokio::join!(
			self.stdout_task.take().unwrap(),
			self.stderr_task.take().unwrap()
		);
		self.stdout = stdout.unwrap()?;
		stderr.unwrap();

		Ok(())
	}
}

#[derive(Debug)]
pub struct CliHookRunner {
	project_dir: Arc<Path>,
}

impl CliHookRunner {
	pub fn new(project_dir: Arc<Path>) -> Self {
		Self { project_dir }
	}
}

impl HookRunner for CliHookRunner {
	fn run(
		&self,
		importer: &Importer,
		script: &str,
	) -> Result<RunningHook, Box<dyn std::error::Error + Send + Sync + 'static>> {
		let (stdin_reader, stdin_writer) = std::io::pipe()?;
		let stdin = async_pipe_writer(stdin_writer)?;
		let cwd = self.project_dir.join(&**importer);
		let script = script.to_string();

		let task = tokio::spawn(async move {
			execute_script_with_input("hook", cwd, &script, vec![], stdin_reader).await
		});

		Ok(RunningHook {
			stdin: Box::pin(stdin),
			output: async move { task.await?.map_err(Into::into) }.boxed(),
		})
	}
}

#[allow(clippy::unnecessary_wraps)]
fn async_pipe_writer(writer: PipeWriter) -> std::io::Result<impl futures::AsyncWrite + Send> {
	#[cfg(unix)]
	{
		let fd = std::os::fd::OwnedFd::from(writer);
		Ok(tokio::net::unix::pipe::Sender::from_owned_fd(fd)?.compat_write())
	}
	#[cfg(windows)]
	{
		let handle = std::os::windows::io::OwnedHandle::from(writer);
		Ok(tokio::fs::File::from_std(std::fs::File::from(handle)).compat_write())
	}
}
