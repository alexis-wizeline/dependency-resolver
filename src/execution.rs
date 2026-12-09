use std::{
    cmp,
    collections::{HashMap, VecDeque},
    panic::{RefUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, Sender, channel},
    },
    thread::{self},
};

use thiserror::Error;

struct SharedQueue {
    queue: VecDeque<String>,
}

impl SharedQueue {
    fn new(queue: VecDeque<String>) -> Self {
        Self { queue }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TaskError {
    FailedExecution(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum TaskOutcome {
    Success,
    Failed(TaskError),
    Panicked,
    NotStarted,
    Unknown,
}

struct WorkerTaskResult {
    task_id: String,
    outcome: TaskOutcome,
}

impl WorkerTaskResult {
    fn new(task_id: String, outcome: TaskOutcome) -> Self {
        assert!(
            outcome != TaskOutcome::Unknown && outcome != TaskOutcome::NotStarted,
            "the worker can not move the the status to 'NotStarted' or 'Unknown'"
        );
        Self { task_id, outcome }
    }
}

#[derive(Debug)]
pub struct TaskExecutionResult {
    pub task_id: String,
    outcome: TaskOutcome,
}

impl TaskExecutionResult {
    fn new(task_id: String) -> Self {
        Self {
            task_id,
            outcome: TaskOutcome::Unknown,
        }
    }

    pub fn outcome(&self) -> &TaskOutcome {
        &self.outcome
    }

    fn set_outcome(&mut self, outcome: TaskOutcome) {
        assert!(
            self.outcome == TaskOutcome::Unknown,
            "the current outcome status is not 'Unknown'"
        );
        assert!(
            outcome != TaskOutcome::Unknown,
            "the new outcome can not be the 'Unknown' variant"
        );
        self.outcome = outcome;
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ExecutionError {
    #[error("the number of max workers should be more than 0")]
    InvalidWorkerCount,
    #[error("Invalid input tasks contains {0} as duplicated entry")]
    DuplicatedTask(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum WorkerError {
    Panicked(String),
    SpawnFailed(String),
}

#[derive(Debug)]
pub struct ExecutionReport {
    pub tasks: Vec<TaskExecutionResult>,
    pub worker_errors: Vec<WorkerError>,
}

type Worker = Box<dyn FnOnce() + Send + 'static>;
fn execute_layer_internal<F, S>(
    tasks: Vec<String>,
    max_workers: usize,
    task_fn: F,
    mut spawn_fn: S,
) -> Result<ExecutionReport, ExecutionError>
where
    F: Fn(&str) -> Result<(), TaskError> + Send + Sync + RefUnwindSafe + 'static,
    S: FnMut(Worker) -> std::io::Result<thread::JoinHandle<()>>,
{
    if max_workers == 0 {
        return Err(ExecutionError::InvalidWorkerCount);
    }

    let mut queue: VecDeque<String> = VecDeque::new();
    let mut task_report: HashMap<&str, TaskExecutionResult> = HashMap::with_capacity(tasks.len());
    for task in tasks.iter() {
        if task_report
            .insert(task, TaskExecutionResult::new(task.clone()))
            .is_some()
        {
            return Err(ExecutionError::DuplicatedTask(task.clone()));
        }
        queue.push_back(task.clone());
    }

    let mut worker_errors: Vec<WorkerError> = Vec::new();
    let shared_queue: Arc<Mutex<SharedQueue>> = Arc::new(Mutex::new(SharedQueue::new(queue)));
    let workers = cmp::min(max_workers, tasks.len());
    let mut handlers: Vec<thread::JoinHandle<()>> = vec![];
    let task_fn = Arc::new(task_fn);
    let (tx, rx): (Sender<WorkerTaskResult>, Receiver<WorkerTaskResult>) = channel();
    for _ in 0..workers {
        let shared_queue = Arc::clone(&shared_queue);
        let task_fn = Arc::clone(&task_fn);
        let worker_tx = tx.clone();
        match spawn_fn(Box::new(move || {
            loop {
                let next_task: Option<String> = shared_queue.lock().unwrap().queue.pop_front();
                match next_task {
                    Some(task_id) => {
                        let outcome: TaskOutcome;
                        match catch_unwind(|| task_fn(&task_id)) {
                            Ok(res) => match res {
                                Ok(_) => outcome = TaskOutcome::Success,
                                Err(err) => outcome = TaskOutcome::Failed(err),
                            },
                            Err(_) => outcome = TaskOutcome::Panicked,
                        }
                        worker_tx
                            .send(WorkerTaskResult::new(task_id, outcome))
                            .unwrap();
                    }
                    None => {
                        break;
                    }
                }
            }
        })) {
            Ok(handler) => {
                handlers.push(handler);
            }
            Err(err) => {
                worker_errors.push(WorkerError::SpawnFailed(err.to_string()));
            }
        };
    }

    drop(tx);

    while let Ok(res) = rx.recv() {
        let report = task_report
            .get_mut(res.task_id.as_str())
            .expect("for a task reported by the worker to exist");
        report.set_outcome(res.outcome);
    }

    for handler in handlers {
        match handler.join() {
            Ok(_) => {}
            Err(err) => {
                let message: String;
                if let Some(msg) = err.downcast_ref::<&'static str>() {
                    message = msg.to_string();
                } else if let Some(msg) = err.downcast_ref::<String>() {
                    message = msg.to_owned();
                } else {
                    message = String::from("Worker panicked from an unknow error");
                }
                worker_errors.push(WorkerError::Panicked(message));
            }
        }
    }

    let queue_guard = shared_queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    reconcile_tasks(&queue_guard.queue, &mut task_report);

    Ok(ExecutionReport {
        tasks: task_report.into_values().collect(),
        worker_errors,
    })
}

fn reconcile_tasks(queue: &VecDeque<String>, task_report: &mut HashMap<&str, TaskExecutionResult>) {
    for task in queue.iter() {
        let report = task_report
            .get_mut(task.as_str())
            .expect("Queue tasks must exist in the report");
        report.set_outcome(TaskOutcome::NotStarted);
    }
}

pub fn execute_layer<F>(
    tasks: Vec<String>,
    max_workers: usize,
    task_fn: F,
) -> Result<ExecutionReport, ExecutionError>
where
    F: Fn(&str) -> Result<(), TaskError> + Send + Sync + RefUnwindSafe + 'static,
{
    execute_layer_internal(tasks, max_workers, task_fn, |w: Worker| {
        thread::Builder::new().spawn(w)
    })
}

#[cfg(test)]
mod execution_test {
    use std::{
        collections::HashSet,
        io,
        sync::{
            Condvar,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use super::*;

    #[test]
    fn test_execute_layer_all_tasks_are_present_only_once() {
        let task_number = 45;
        let mut tasks: Vec<String> = vec![];
        let mut counter_map: HashMap<String, AtomicUsize> = HashMap::new();
        for number in 0..task_number {
            tasks.push(format!("task_{}", number));
            counter_map.insert(format!("task_{}", number), AtomicUsize::new(0));
        }

        let arc_map = Arc::new(counter_map);
        let task_map = Arc::clone(&arc_map);
        let exec = move |task_id: &str| -> Result<(), TaskError> {
            if let Some(counter) = task_map.get(task_id) {
                counter.fetch_add(1, Ordering::Relaxed);
            } else {
                panic!("{task_id} does not exist inside the related map");
            }
            Ok(())
        };

        let report = execute_layer(tasks, 3, exec).expect("for no error to come out");
        assert!(report.worker_errors.is_empty());
        assert_eq!(
            task_number,
            report.tasks.len(),
            "the result must include a result for all tasks"
        );
        assert!(
            arc_map.iter().all(|(_, c)| c.load(Ordering::Relaxed) == 1),
            "all tasks must execute just once"
        );

        assert!(
            report
                .tasks
                .iter()
                .all(|res| matches!(&res.outcome, TaskOutcome::Success)),
            "all the outcomes must be success"
        );

        let mut result_set: HashSet<&str> = HashSet::new();
        for task in report.tasks.iter() {
            assert!(
                result_set.insert(&task.task_id),
                "{} should appear just once",
                task.task_id
            );
            assert!(
                arc_map.contains_key(&task.task_id),
                "{} must be present in the input",
                &task.task_id
            );
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum GateStatus {
        Waiting,
        Released,
        TimedOut,
    }
    struct GateState {
        arrived: usize,
        status: GateStatus,
    }

    #[test]
    fn test_execute_layer_respects_concurrency_limit() {
        for max_workers in [1, 2, 4] {
            let task_count = 32;
            let tasks: Vec<String> = (0..task_count).map(|i| format!("task_{i}")).collect();

            let active = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));

            let task_active = Arc::clone(&active);
            let task_peak = Arc::clone(&peak);

            let gate = Arc::new((
                Mutex::new(GateState {
                    arrived: 0,
                    status: GateStatus::Waiting,
                }),
                Condvar::new(),
            ));
            let task_gate: Arc<(Mutex<GateState>, Condvar)> = Arc::clone(&gate);
            let report = execute_layer(tasks, max_workers, move |_| {
                let running = task_active.fetch_add(1, Ordering::SeqCst) + 1;
                task_peak.fetch_max(running, Ordering::SeqCst);

                let (mutex, cvar) = &*task_gate;
                let mut state = mutex.lock().unwrap();

                if state.status == GateStatus::Waiting {
                    state.arrived += 1;

                    if state.arrived == max_workers {
                        state.status = GateStatus::Released;
                        cvar.notify_all();
                    } else {
                        let (new_state, result) = cvar
                            .wait_timeout_while(state, Duration::from_secs(5), |state| {
                                state.status == GateStatus::Waiting
                            })
                            .unwrap();

                        state = new_state;
                        if result.timed_out() && state.status == GateStatus::Waiting {
                            state.status = GateStatus::TimedOut;
                            cvar.notify_all();
                        }
                    }
                }

                drop(state);
                task_active.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            })
            .expect("for no error to come out");

            assert!(report.worker_errors.is_empty());
            assert_eq!(report.tasks.len(), task_count);
            assert!(
                report
                    .tasks
                    .iter()
                    .all(|res| { matches!(&res.outcome, TaskOutcome::Success) }),
                "all tasks should succeed"
            );

            let state = gate.0.lock().unwrap();
            assert_eq!(state.status, GateStatus::Released);
            assert_eq!(state.arrived, max_workers);

            let observed_peak = peak.load(Ordering::SeqCst);

            assert_eq!(observed_peak, max_workers);
            assert_eq!(active.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn test_execute_layer_collects_all_results() {
        let task_count = 32;
        let mut outcome_map: HashMap<String, TaskOutcome> = HashMap::new();
        let mut tasks: Vec<String> = Vec::new();
        for i in 0..task_count {
            tasks.push(format!("Task_{i}"));
            match i % 3 {
                0 => {
                    outcome_map.insert(format!("Task_{i}"), TaskOutcome::Panicked);
                }
                2 => {
                    outcome_map.insert(
                        format!("Task_{i}"),
                        TaskOutcome::Failed(TaskError::FailedExecution(String::from(""))),
                    );
                }
                _ => {
                    outcome_map.insert(format!("Task_{i}"), TaskOutcome::Success);
                }
            }
        }

        let outcome_map = Arc::new(outcome_map);
        let task_outcome_map = Arc::clone(&outcome_map);
        let report = execute_layer(tasks, 3, move |task_id| {
            match task_outcome_map.get(task_id) {
                Some(TaskOutcome::Failed(_)) => {
                    return Err(TaskError::FailedExecution(String::from("")));
                }
                Some(TaskOutcome::Panicked) => panic!("you say die I died"),
                _ => return Ok(()),
            }
        })
        .expect("for no error to come out");

        assert!(report.worker_errors.is_empty());
        assert_eq!(report.tasks.len(), task_count);
        for t in report.tasks.iter() {
            assert_eq!(
                t.outcome(),
                outcome_map
                    .get(&t.task_id)
                    .unwrap_or(&TaskOutcome::NotStarted)
            );
        }
    }

    #[test]
    fn test_execute_layers_validates_workers() {
        let counter = Arc::new(AtomicUsize::new(0));
        let task_counter = Arc::clone(&counter);
        let result = execute_layer(
            vec!["A".to_string(), "B".to_string()],
            0,
            move |_| -> Result<(), TaskError> {
                task_counter.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        );

        assert!(
            counter.load(Ordering::Relaxed) == 0,
            "not worker should run"
        );
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), ExecutionError::InvalidWorkerCount);
    }

    #[test]
    fn test_execute_layers_validate_duplicateds() {
        let counter = Arc::new(AtomicUsize::new(0));
        let tas_counter = Arc::clone(&counter);
        let result = execute_layer(
            vec!["A".to_string(), "B".to_string(), "A".to_string()],
            3,
            move |_| -> Result<(), TaskError> {
                tas_counter.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        );
        assert!(counter.load(Ordering::SeqCst) == 0, "not worker should run");
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err(),
            ExecutionError::DuplicatedTask("A".to_string())
        );
    }

    #[test]
    fn test_execute_layers_empty_request_returnt_empty_result() {
        let counter = Arc::new(AtomicUsize::new(0));
        let task_counter = Arc::clone(&counter);
        let result = execute_layer(vec![], 1, move |_: &str| -> Result<(), TaskError> {
            task_counter.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
        .expect("for the executio to don't fail");
        assert!(
            counter.load(Ordering::Relaxed) == 0,
            "no executions should run for empty request"
        );
        assert!(result.worker_errors.is_empty());
        assert!(result.tasks.is_empty());
    }

    #[test]
    fn test_execute_layer_internal_report_spawn_failed() {
        for tasks_number in [5, 10, 20] {
            let tasks: Vec<String> = (0..tasks_number)
                .map(|index| format!("task_{index}"))
                .collect();
            let task_set: HashSet<String> = (0..tasks_number)
                .map(|index| format!("task_{index}"))
                .collect();

            let mut attemps = 0;
            let fake_spawn = |_| {
                attemps += 1;
                Err(std::io::Error::new(std::io::ErrorKind::Other, "oh no!"))
            };
            let counter = Arc::new(AtomicUsize::new(0));
            let task_counter = Arc::clone(&counter);
            let report = execute_layer_internal(
                tasks,
                4,
                move |_| -> Result<(), TaskError> {
                    task_counter.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                },
                fake_spawn,
            )
            .expect("completion");
            assert_eq!(counter.load(Ordering::Relaxed), 0);
            assert_eq!(attemps, 4);
            assert_eq!(report.worker_errors.len(), 4);
            assert!(
                report
                    .worker_errors
                    .iter()
                    .all(|err| matches!(&err, WorkerError::SpawnFailed(_)))
            );
            assert_eq!(report.tasks.len(), tasks_number);
            let mut result_task_set: HashSet<&str> = HashSet::new();
            for task in report.tasks.iter() {
                assert!(result_task_set.insert(&task.task_id));
            }
            assert_eq!(result_task_set.len(), task_set.len());
            assert!(result_task_set.iter().all(|id| task_set.contains(*id)));
            assert!(
                report
                    .tasks
                    .iter()
                    .all(|out| matches!(&out.outcome(), TaskOutcome::NotStarted))
            );
        }
    }

    #[test]
    fn test_execute_layer_internal_handles_the_report_with_partial_workers() {
        for spawn_errors in [1, 2, 3] {
            let task_number = 10;
            let tasks: Vec<String> = (0..task_number)
                .map(|index| format!("tasks_{index}"))
                .collect();
            let task_counters: HashMap<String, AtomicUsize> = (0..task_number)
                .map(|index| (format!("tasks_{index}"), AtomicUsize::new(0)))
                .collect();

            let workers = 4;
            let mut attemps = 0;
            let spawn_fn = |worker: Worker| {
                attemps += 1;
                if attemps <= workers - spawn_errors {
                    return thread::Builder::new().spawn(worker);
                }

                Err(io::Error::new(io::ErrorKind::Other, "ouch"))
            };
            let tp_counters = Arc::new(task_counters);
            let task_tp_counters = Arc::clone(&tp_counters);
            let report = execute_layer_internal(
                tasks,
                workers,
                move |id| {
                    if let Some(counter) = task_tp_counters.get(id) {
                        counter.fetch_add(1, Ordering::Relaxed);
                    } else {
                        panic!("{id} does not exist in the expected tasks to be called");
                    }
                    Ok(())
                },
                spawn_fn,
            )
            .expect("to worke with failures");
            assert_eq!(attemps, workers);
            assert_eq!(report.worker_errors.len(), spawn_errors);
            assert!(
                report
                    .worker_errors
                    .iter()
                    .all(|err| matches!(&err, WorkerError::SpawnFailed(_)))
            );
            assert!(
                tp_counters
                    .iter()
                    .all(|(_, counter)| matches!(counter.load(Ordering::Relaxed), 1))
            );
            assert_eq!(report.tasks.len(), tp_counters.len());
            let mut reported_set: HashSet<&str> = HashSet::new();
            for reported_task in report.tasks.iter() {
                assert!(reported_set.insert(&reported_task.task_id));
                assert!(tp_counters.contains_key(&reported_task.task_id));
                assert_eq!(reported_task.outcome(), &TaskOutcome::Success)
            }
        }
    }

    #[test]
    fn test_execute_layer_internal_invalid_input_does_not_invoke_the_spawn_fn() {
        let mut attemps = 0;
        let report = execute_layer_internal(
            vec!["A".to_string(), "B".to_string(), "A".to_string()],
            2,
            |_| Ok(()),
            |w: Worker| {
                attemps += 1;
                thread::Builder::new().spawn(w)
            },
        );
        assert!(report.is_err());
        assert_eq!(attemps, 0);

        let report = execute_layer_internal(
            vec!["A".to_string(), "B".to_string()],
            0,
            |_| Ok(()),
            |w: Worker| {
                attemps += 1;
                thread::Builder::new().spawn(w)
            },
        );
        assert!(report.is_err());
        assert_eq!(attemps, 0);

        let report = execute_layer_internal(
            vec![],
            2,
            |_| Ok(()),
            |w: Worker| {
                attemps += 1;
                thread::Builder::new().spawn(w)
            },
        );
        assert!(report.is_ok());
        assert_eq!(attemps, 0);
    }

    #[test]
    fn test_execute_layer_internal_handles_unexpected_worker_all_termination() {
        let tasks_num = 5;
        let tasks: Vec<String> = (0..tasks_num)
            .map(|index| format!("task_{index}"))
            .collect();
        let task_set: HashSet<String> = (0..tasks_num)
            .map(|index| format!("task_{index}"))
            .collect();

        let mut spawn_attemps = 0;
        let counter = Arc::new(AtomicUsize::new(0));
        let task_counter = Arc::clone(&counter);
        let report = execute_layer_internal(
            tasks,
            1,
            move |_| {
                task_counter.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
            |worker: Worker| {
                spawn_attemps += 1;
                drop(worker);
                thread::Builder::new().spawn(|| {
                    panic!("I just panicked");
                })
            },
        )
        .expect("a report");

        assert_eq!(spawn_attemps, 1);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        assert_eq!(report.worker_errors.len(), 1);
        assert_eq!(
            report.worker_errors,
            vec![WorkerError::Panicked("I just panicked".to_string())]
        );
        assert_eq!(report.tasks.len(), task_set.len());
        let mut reported_set: HashSet<&str> = HashSet::new();
        for result_task in report.tasks.iter() {
            assert!(reported_set.insert(&result_task.task_id));
            assert!(task_set.contains(&result_task.task_id));
            assert_eq!(result_task.outcome(), &TaskOutcome::NotStarted);
        }
    }

    #[test]
    fn test_execute_layer_internal_set_handles_unexpected_worker_partial_termination() {
        let task_num = 10;
        let tasks: Vec<String> = (0..task_num).map(|i| format!("task_{i}")).collect();
        let mut task_counters: HashMap<String, AtomicUsize> = HashMap::new();
        for task in tasks.iter() {
            task_counters.insert(task.clone(), AtomicUsize::new(0));
        }

        let counters = Arc::new(task_counters);
        let task_counters = Arc::clone(&counters);
        let workers = 2;
        let mut attemps = 0;
        let report = execute_layer_internal(
            tasks,
            workers,
            move |task_id| {
                if let Some(counter) = task_counters.get(task_id) {
                    counter.fetch_add(1, Ordering::Relaxed);
                } else {
                    panic!("expect {task_id} to exist in the counters");
                }
                Ok(())
            },
            |worker| {
                attemps += 1;
                if attemps < workers {
                    drop(worker);
                    return thread::Builder::new().spawn(|| {
                        panic!("sorry i just die");
                    });
                }
                thread::Builder::new().spawn(worker)
            },
        )
        .expect("to not fail");

        assert_eq!(attemps, workers);
        assert_eq!(
            report.worker_errors,
            vec![WorkerError::Panicked("sorry i just die".to_string())]
        );
        assert_eq!(report.tasks.len(), counters.iter().len());
        assert!(
            counters
                .iter()
                .all(|(_, counter)| matches!(counter.load(Ordering::Relaxed), 1))
        );

        let mut reported_set: HashSet<&str> = HashSet::new();
        for reported_task in report.tasks.iter() {
            assert!(reported_set.insert(&reported_task.task_id));
            assert!(counters.contains_key(&reported_task.task_id));
            assert_eq!(reported_task.outcome(), &TaskOutcome::Success);
        }
    }

    #[test]
    fn test_task_execution_result_set_outcome_can_set_valid_transitions() {
        let mut result = TaskExecutionResult::new("A".to_string());
        assert_eq!(result.outcome(), &TaskOutcome::Unknown);
        result.set_outcome(TaskOutcome::Success);
        assert_eq!(result.outcome(), &TaskOutcome::Success);

        let mut result = TaskExecutionResult::new("A".to_string());
        result.set_outcome(TaskOutcome::Panicked);
        assert_eq!(result.outcome(), &TaskOutcome::Panicked);

        let mut result = TaskExecutionResult::new("A".to_string());
        result.set_outcome(TaskOutcome::NotStarted);
        assert_eq!(result.outcome(), &TaskOutcome::NotStarted);

        let mut result = TaskExecutionResult::new("A".to_string());
        result.set_outcome(TaskOutcome::Failed(TaskError::FailedExecution(
            "Just a test".to_string(),
        )));
        assert_eq!(
            result.outcome(),
            &TaskOutcome::Failed(TaskError::FailedExecution("Just a test".to_string()))
        );
    }

    #[test]
    #[should_panic = "the new outcome can not be the 'Unknown' variant"]
    fn test_task_execution_result_set_outcome_fail_when_set_to_unknown() {
        let mut result = TaskExecutionResult::new(String::from("A"));
        result.set_outcome(TaskOutcome::Unknown);
    }

    #[test]
    #[should_panic = "the current outcome status is not 'Unknown'"]
    fn test_task_execution_result_set_outcome_fail_when_not_in_uknown() {
        let mut result = TaskExecutionResult::new("A".to_string());
        assert_eq!(result.outcome(), &TaskOutcome::Unknown);
        result.set_outcome(TaskOutcome::Success);
        assert_eq!(result.outcome(), &TaskOutcome::Success);
        result.set_outcome(TaskOutcome::NotStarted);
    }

    #[test]
    fn test_reconcile_tasks_reconcile_to_not_started_status_when_in_queue() {
        let queue: VecDeque<String> = VecDeque::from(["A".to_string(), "C".to_string()]);
        let mut report: HashMap<&str, TaskExecutionResult> = HashMap::from([
            ("A", TaskExecutionResult::new("A".to_string())),
            ("B", TaskExecutionResult::new("B".to_string())),
            ("C", TaskExecutionResult::new("C".to_string())),
            (
                "D",
                TaskExecutionResult {
                    task_id: "D".to_string(),
                    outcome: TaskOutcome::Success,
                },
            ),
            (
                "E",
                TaskExecutionResult {
                    task_id: "E".to_string(),
                    outcome: TaskOutcome::Failed(TaskError::FailedExecution(
                        "just because".to_string(),
                    )),
                },
            ),
            (
                "F",
                TaskExecutionResult {
                    task_id: "F".to_string(),
                    outcome: TaskOutcome::Panicked,
                },
            ),
        ]);

        reconcile_tasks(&queue, &mut report);
        assert_eq!(report["A"].outcome(), &TaskOutcome::NotStarted);
        assert_eq!(report["C"].outcome(), &TaskOutcome::NotStarted);
        assert_eq!(report["B"].outcome(), &TaskOutcome::Unknown);
        assert_eq!(report["D"].outcome(), &TaskOutcome::Success);
        assert_eq!(
            report["E"].outcome(),
            &TaskOutcome::Failed(TaskError::FailedExecution("just because".to_string()))
        );
        assert_eq!(report["F"].outcome(), &TaskOutcome::Panicked);
    }

    #[test]
    #[should_panic = "the current outcome status is not 'Unknown'"]
    fn test_reconcile_tasks_only_panic_when_status_is_not_unkwnow_and_still_in_queue() {
        let queue: VecDeque<String> = VecDeque::from(["A".to_string()]);
        let mut report: HashMap<&str, TaskExecutionResult> = HashMap::from([(
            "A",
            TaskExecutionResult {
                task_id: "A".to_string(),
                outcome: TaskOutcome::Success,
            },
        )]);
        reconcile_tasks(&queue, &mut report);
    }

    #[test]
    #[should_panic = "Queue tasks must exist in the report"]
    fn test_reconcile_tasks_panics_when_task_in_queu_not_in_report() {
        let queue: VecDeque<String> = VecDeque::from(["Z".to_string()]);
        let mut report: HashMap<&str, TaskExecutionResult> = HashMap::from([
            ("A", TaskExecutionResult::new("A".to_string())),
            ("B", TaskExecutionResult::new("B".to_string())),
            ("C", TaskExecutionResult::new("C".to_string())),
        ]);

        reconcile_tasks(&queue, &mut report);
    }

    #[test]
    fn test_worker_task_result_can_be_initialized_with_valid_outcomes() {
        let task_id = String::from("A");
        let result = WorkerTaskResult::new(task_id.clone(), TaskOutcome::Success);
        assert_eq!(result.task_id, task_id);
        assert_eq!(result.outcome, TaskOutcome::Success);
        let result = WorkerTaskResult::new(task_id.clone(), TaskOutcome::Panicked);
        assert_eq!(result.task_id, task_id);
        assert_eq!(result.outcome, TaskOutcome::Panicked);
        let result = WorkerTaskResult::new(
            task_id.clone(),
            TaskOutcome::Failed(TaskError::FailedExecution("error out".to_string())),
        );
        assert_eq!(result.task_id, task_id);
        assert_eq!(
            result.outcome,
            TaskOutcome::Failed(TaskError::FailedExecution("error out".to_string()))
        )
    }

    #[test]
    #[should_panic = "the worker can not move the the status to 'NotStarted' or 'Unknown'"]
    fn test_worker_task_result_panics_whne_init_with_unknown_variant() {
        WorkerTaskResult::new("X".to_string(), TaskOutcome::Unknown);
    }

    #[test]
    #[should_panic = "the worker can not move the the status to 'NotStarted' or 'Unknown'"]
    fn test_worker_task_result_panics_whne_init_with_not_started_variant() {
        WorkerTaskResult::new("X".to_string(), TaskOutcome::NotStarted);
    }
}
