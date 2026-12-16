//! 安装、升级和卸载共用的文件占用重试。

use std::{
    cell::{Cell, RefCell},
    io,
    path::Path,
    rc::Rc,
};

type FileLockPrompt = Rc<dyn Fn(&Path, &[String]) -> bool>;

struct PromptState {
    prompt: FileLockPrompt,
    cancelled: Cell<bool>,
}

thread_local! {
    static FILE_LOCK_PROMPT: RefCell<Option<Rc<PromptState>>> = const { RefCell::new(None) };
}

#[must_use]
pub struct FileLockPromptGuard(Option<Rc<PromptState>>);

impl Drop for FileLockPromptGuard {
    fn drop(&mut self) {
        FILE_LOCK_PROMPT.with(|prompt| prompt.replace(self.0.take()));
    }
}

pub fn set_file_lock_prompt(prompt: Option<FileLockPrompt>) -> FileLockPromptGuard {
    let state = prompt.map(|prompt| {
        Rc::new(PromptState {
            prompt,
            cancelled: Cell::new(false),
        })
    });
    FileLockPromptGuard(FILE_LOCK_PROMPT.with(|current| current.replace(state)))
}

pub fn file_lock_cancelled() -> bool {
    FILE_LOCK_PROMPT.with(|current| {
        current
            .borrow()
            .as_ref()
            .is_some_and(|state| state.cancelled.get())
    })
}

#[cfg(windows)]
pub(super) fn has_file_lock_prompt() -> bool {
    FILE_LOCK_PROMPT.with(|prompt| prompt.borrow().is_some())
}

pub fn is_file_in_use(error: &io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33 | 1224))
}

pub fn retry_file_io<T>(
    paths: &[&Path],
    mut operation: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    #[cfg(not(windows))]
    {
        let _ = paths;
        operation()
    }
    #[cfg(windows)]
    {
        use crate::platform::file_lock;
        use std::{thread, time::Duration};
        let Some(state) = FILE_LOCK_PROMPT.with(|prompt| prompt.borrow().clone()) else {
            return operation();
        };
        if state.cancelled.get() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut error = match operation() {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let definite_lock = is_file_in_use(&error);
        if definite_lock {
            for _ in 0..2 {
                thread::sleep(Duration::from_millis(200));
                match operation() {
                    Ok(value) => return Ok(value),
                    Err(next) if is_file_in_use(&next) => error = next,
                    Err(next) if next.raw_os_error() == Some(5) => {
                        error = next;
                        break;
                    }
                    Err(next) => return Err(next),
                }
            }
        } else if error.raw_os_error() != Some(5) {
            return Err(error);
        }

        let Some(fallback) = paths
            .iter()
            .copied()
            .find(|path| path.exists())
            .or_else(|| paths.first().copied())
        else {
            return Err(error);
        };
        let mut occupied = paths.iter().filter_map(|path| {
            let holders = file_lock::holders(path);
            (!holders.is_empty()).then_some((*path, holders))
        });
        let locked = occupied.next();
        if locked.is_none() && !definite_lock {
            return Err(error);
        }
        let unambiguous_path = occupied.next().is_none();
        let (path, holders) = locked.unwrap_or_else(|| (fallback, Vec::new()));
        let can_close = is_file_in_use(&error) && unambiguous_path && holders.len() == 1;
        let approved: Vec<_> = holders
            .into_iter()
            .filter(|holder| can_close && file_lock::can_close(holder))
            .collect();
        let labels: Vec<_> = approved.iter().map(file_lock::label).collect();
        if !(state.prompt)(path, &labels) {
            state.cancelled.set(true);
            return Err(io::ErrorKind::Interrupted.into());
        }

        if crate::env::check_game_running().unwrap_or(true) {
            return Err(error);
        }
        match operation() {
            Ok(value) => return Ok(value),
            Err(next) if is_file_in_use(&next) || next.raw_os_error() == Some(5) => error = next,
            Err(next) => return Err(next),
        }
        if !approved.is_empty() && is_file_in_use(&error) {
            file_lock::request_close(path, &approved);
        }
        for _ in 0..10 {
            match operation() {
                Ok(value) => return Ok(value),
                Err(next) if is_file_in_use(&next) || next.raw_os_error() == Some(5) => {
                    error = next
                }
                Err(next) => return Err(next),
            }
            thread::sleep(Duration::from_millis(250));
        }
        Err(error)
    }
}
