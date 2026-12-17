use std::sync::{Condvar, Mutex};

/// Shared count of active cages across runtimes. A cage is completed after
/// its last thread is retired; the host waits until every cage is complete.
#[derive(Default, Debug)]
pub struct LindCageManager {
    completion: Mutex<CageCompletion>,
    condvar: Condvar,
}

#[derive(Default, Debug)]
struct CageCompletion {
    cage_count: i32,
    exit_code: i32,
}

impl LindCageManager {
    pub fn new(value: i32) -> Self {
        Self {
            completion: Mutex::new(CageCompletion { cage_count: value, exit_code: 0 }),
            condvar: Condvar::new(),
        }
    }

    pub fn increment(&self) {
        self.completion.lock().unwrap().cage_count += 1;
    }

    pub fn decrement(&self) {
        self.cage_exited(0);
    }

    pub fn decrement_and_is_zero(&self) -> bool {
        self.complete_cage(Some(0))
    }

    pub fn cage_exited(&self, exit_code: i32) {
        self.complete_cage(Some(exit_code));
    }

    /// Retire a fork child without overwriting the initial cage's exit status.
    pub fn child_exited(&self) {
        self.complete_cage(None);
    }

    fn complete_cage(&self, exit_code: Option<i32>) -> bool {
        let mut completion = self.completion.lock().unwrap();
        assert!(completion.cage_count > 0, "Cage count should never be negative");
        completion.cage_count -= 1;
        if let Some(exit_code) = exit_code {
            completion.exit_code = exit_code;
        }
        if completion.cage_count == 0 {
            self.condvar.notify_all();
            true
        } else {
            false
        }
    }

    pub fn wait(&self) -> i32 {
        let mut completion = self.completion.lock().unwrap();
        while completion.cage_count > 0 {
            completion = self.condvar.wait(completion).unwrap();
        }
        completion.exit_code
    }
}

#[cfg(test)]
mod tests {
    use super::LindCageManager;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    #[test]
    fn waits_for_last_cage_not_initial_cage() {
        let manager = Arc::new(LindCageManager::new(1));
        manager.increment();
        let waiter = manager.clone();
        let (sender, receiver) = mpsc::channel();
        let worker = std::thread::spawn(move || sender.send(waiter.wait()).unwrap());
        manager.cage_exited(7);
        assert!(matches!(receiver.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)));
        manager.cage_exited(42);
        assert_eq!(receiver.recv_timeout(Duration::from_secs(5)).unwrap(), 42);
        worker.join().unwrap();
    }

    #[test]
    fn completion_before_wait_preserves_exit_code() {
        let manager = LindCageManager::new(1);
        manager.cage_exited(13);
        assert_eq!(manager.wait(), 13);
    }

    #[test]
    fn child_exit_does_not_replace_initial_cage_status() {
        let manager = LindCageManager::new(1);
        manager.increment();
        manager.cage_exited(7);
        manager.child_exited();
        assert_eq!(manager.wait(), 7);
    }
}
