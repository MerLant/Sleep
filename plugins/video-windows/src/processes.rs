//! Which processes belong to a program, and which programs can be captured.

#[derive(Debug, Clone, PartialEq)]
pub struct Process {
    pub id: u32,
    pub parent: u32,
    /// `chrome` for `chrome.exe`.
    pub name: String,
}

/// A process and those that have started it, as far as they still run.
fn line(processes: &[Process], id: u32) -> Vec<&Process> {
    let mut line: Vec<&Process> = vec![];
    let mut next = id;
    while let Some(process) = processes.iter().find(|p| p.id == next) {
        // Numbers are used again, so this may be a circle.
        if line.contains(&process) {
            break;
        }
        line.push(process);
        next = process.parent;
    }
    line
}

/// Programs among these processes that can be captured without us. A process is
/// heard with all that it has started, which for the shell is nearly everything.
pub fn programs(processes: &[Process], candidates: &[u32], us: u32, shell: u32) -> Vec<String> {
    let ours: Vec<&str> = line(processes, us).iter().map(|p| p.name.as_str()).collect();
    let shell = processes.iter().find(|p| p.id == shell).map(|p| p.name.as_str());
    let mut names: Vec<String> = processes
        .iter()
        .filter(|p| candidates.contains(&p.id))
        .map(|p| p.name.as_str())
        // The frame around apps from the store; these have processes of their own.
        .filter(|n| !ours.contains(n) && shell != Some(n) && *n != "ApplicationFrameHost")
        .map(str::to_owned)
        .collect();
    names.sort_by_cached_key(|n| (n.to_lowercase(), n.clone()));
    names.dedup();
    names
}

/// The topmost processes of these programs. None is below another one, or it would
/// be heard twice.
pub fn roots(processes: &[Process], names: &[String]) -> Vec<u32> {
    let wanted = |p: &Process| names.contains(&p.name);
    let above = |p: &Process| line(processes, p.id).into_iter().skip(1).any(wanted);
    processes.iter().filter(|p| wanted(p) && !above(p)).map(|p| p.id).collect()
}

/// Those of these programs that others of them have started, every time they run.
pub fn started(processes: &[Process], names: &[String]) -> Vec<String> {
    let roots = roots(processes, names);
    let apart = |name: &String| processes.iter().any(|p| p.name == *name && roots.contains(&p.id));
    let runs = |name: &String| processes.iter().any(|p| p.name == *name);
    names.iter().filter(|n| runs(n) && !apart(n)).cloned().collect()
}
