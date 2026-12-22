//! The Tasks page, opened from the sidebar: the tasks the person set (`dogmind_agent::schedule`), and what every session has going or waiting in the background. And the clock
//! that starts a task when its time comes: a session of its own, out of sight like any session at work that is not the one shown, in the task's folder, with the task's words as
//! its first message. It runs in Auto, and what Auto still asks waits for the person.

use super::*;
use dogmind_agent::schedule::{self, How, NaiveDay, Repeat, Run, Task};

const REPEATS: [(Repeat, &str); 6] = [(Repeat::Once, "Once"), (Repeat::Hourly, "Every hour"), (Repeat::Daily, "Every day"), (Repeat::Weekdays, "Monday to Friday"), (Repeat::Weekly, "Every week"), (Repeat::Monthly, "Every month")];
const WEEKDAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
/// How many tasks there may be, and how many rows of what goes on are listed.
const MOST_TASKS: usize = 50;
const MOST_GOING: usize = 50;
/// A connection a task needs, and which failed, is asked for again after this.
const CONNECT_AGAIN: std::time::Duration = std::time::Duration::from_secs(300);
/// Tasks that could not be read or written are read again after this: what held the file may have let go of it.
const READ_AGAIN: std::time::Duration = std::time::Duration::from_secs(60);
const PROMPT_LINES: i32 = 6;
/// The fields of the form for a task.
const NAME_FIELD: usize = 0;
const DAY_FIELD: usize = 1;
const TIME_FIELD: usize = 2;
const FOLDER_FIELD: usize = 3;

/// What a session has going or waiting, as a row says it.
struct Going {
    /// The session's file; none for the one on screen, which may have none yet.
    session: Option<PathBuf>,
    id: String,
    words: String,
    detail: String,
}

struct TaskForm {
    /// The task being changed; none for a new one.
    id: Option<u64>,
    repeat: Repeat,
    weekday: u32,
    /// Delete was pressed once.
    sure: bool,
}

pub(super) struct Tasks {
    kept: Vec<Task>,
    loaded: bool,
    /// Why the tasks could not be read or written: nothing is started or changed while it stands.
    problem: Option<String>,
    read_at: std::time::Instant,
    /// Those the person asked to run now, that have not begun.
    asked: Vec<u64>,
    /// The task whose run is the session on screen.
    pub(super) on_screen: Option<u64>,
    /// The turn on screen is one a task began, and runs in Auto until it ends.
    pub(super) by_itself: bool,
    asked_to_connect: Option<std::time::Instant>,
    going: Vec<Going>,
    /// What the page says of each task and of what goes on, to know when it is to be laid out again.
    said: Vec<String>,
    form: Option<TaskForm>,
    /// For each task: its switch, Run now, Edit, and the last run. For each thing going on: open its session, and stop it.
    task_buttons: Vec<[HWND; 4]>,
    going_buttons: Vec<[HWND; 2]>,
    pub(super) button: HWND,
    pub(super) prompt: HWND,
    repeat: HWND,
    weekday: HWND,
}

impl Tasks {
    pub(super) unsafe fn new(window: HWND, pane: HWND, prompt: HWND) -> Tasks {
        Tasks {
            kept: Vec::new(), loaded: false, problem: None, read_at: std::time::Instant::now(), asked: Vec::new(), on_screen: None, by_itself: false, asked_to_connect: None, going: Vec::new(), said: Vec::new(), form: None,
            task_buttons: Vec::new(), going_buttons: Vec::new(),
            button: make_button(window, ID_TASKS, "", ButtonKind::Nav, theme::sidebar()),
            prompt,
            repeat: make_button(pane, ID_TASK_REPEAT, "", ButtonKind::Select, theme::background()),
            weekday: make_button(pane, ID_TASK_WEEKDAY, "", ButtonKind::Select, theme::background()),
        }
    }

    pub(super) fn controls(&self) -> Vec<HWND> {
        self.task_buttons.iter().flatten().chain(self.going_buttons.iter().flatten()).copied().chain([self.prompt, self.repeat, self.weekday]).collect()
    }
}

/// When a task runs, in words.
fn when_words(task: &Task) -> String {
    let time = format!("{:02}:{:02}", task.hour, task.minute);
    match task.repeat {
        Repeat::Once => tf("Once, on {0} at {1}", &[&task.date.map_or(String::new(), |date| date.to_string()), &time]),
        Repeat::Hourly => tf("Every hour, at minute {0}", &[&task.minute]),
        Repeat::Daily => tf("Every day at {0}", &[&time]),
        Repeat::Weekdays => tf("Monday to Friday at {0}", &[&time]),
        Repeat::Weekly => tf("Every {0} at {1}", &[&t(WEEKDAYS[task.weekday as usize % 7]), &time]),
        Repeat::Monthly => tf("Day {0} of every month at {1}", &[&task.day, &time]),
    }
}

/// A moment as the schedule keeps it, as it reads now: the time alone today.
fn moment_words(at: &str) -> String {
    dogmind_agent::message::clock_words(&at.replacen('T', " ", 1), &dogmind_agent::message::written_now())
}

/// How a task stands: at work, about to be, or how its last run went and when. Whether that is something to look into.
fn state_words(task: &Task, running: bool, due: bool) -> (String, bool) {
    if running {
        return (t("Running now").to_string(), false);
    }
    if due {
        return (t("Starts when the model is connected and no other task is running").to_string(), false);
    }
    let Some(run) = &task.last else { return (t("Has not run yet").to_string(), false) };
    let at = moment_words(&run.at);
    match run.how {
        How::Done => (tf("Last run {0}: done", &[&at]), false),
        How::Failed => (tf("Last run {0}: it stopped with an error", &[&at]), true),
        // (one that began and is not at work was cut short as the app was closed)
        How::Stopped | How::Started => (tf("Last run {0}: stopped before it was done", &[&at]), true),
        How::NoFolder => (tf("Last run {0}: its folder was not there", &[&at]), true),
    }
}

/// How long, to the minute: a page that says it is laid out again no more often.
fn minutes_words(seconds: u64) -> String {
    match seconds {
        0..=59 => t("less than a minute").to_string(),
        60..=3599 => tf("{0} min", &[&(seconds / 60)]),
        _ => tf("{0} h {1} min", &[&(seconds / 3600), &(seconds % 3600 / 60)]),
    }
}

/// A row of the page: its name, what is said under it, a switch at its right end, and its buttons.
unsafe fn row(form: &mut Form, name: &str, said: &[(String, u32)], switch: Option<HWND>, buttons: &[HWND]) {
    let (height, across, tall) = (form.s(ds::size::CONTROL), form.s(ds::size::TOGGLE_WIDTH), form.s(ds::size::TOGGLE_HEIGHT));
    let room = form.width - switch.map_or(0, |_| across + form.s(ds::space::M));
    form.shapes.push(Shape::Text { area: rect(0, form.y, room, height), text: name.to_string(), font: FontKind::Strong, color: theme::text(), flags: ONE_LINE });
    if let Some(switch) = switch {
        form.put(switch, form.width - across, form.y + (height - tall) / 2, across, tall);
        form.used.push(switch);
    }
    form.y += height;
    for (words, color) in said {
        form.note(words, *color);
        form.y -= form.s(ds::space::S);
    }
    form.y += form.s(ds::space::S);
    form.buttons(0, buttons);
    form.shapes.push(Shape::Fill { area: rect(0, form.y, form.width, form.s(ds::space::PIXEL).max(1)), color: theme::line() });
    form.y += form.s(ds::space::M);
}

impl App {
    /// The tasks, read when they are first wanted: while conversations are locked, or are being changed, they cannot be.
    unsafe fn tasks_ready(&mut self) -> bool {
        if self.crypt.is_locked() || self.crypt.work.is_some() {
            return false;
        }
        if !self.tasks.loaded || self.tasks.problem.is_some() && self.tasks.read_at.elapsed() >= READ_AGAIN {
            self.tasks.loaded = true;
            self.tasks.read_at = std::time::Instant::now();
            match schedule::load(&self.folder) {
                Ok(kept) => (self.tasks.kept, self.tasks.problem) = (kept, None),
                Err(error) => self.tasks.problem = Some(tf("The tasks could not be read, and none is started: {0}", &[&t(&error)])),
            }
            self.tasks_changed();
        }
        self.tasks.problem.is_none()
    }

    /// The tasks go from memory with the key: they are read again when it is back.
    pub(super) unsafe fn tasks_locked(&mut self) {
        self.tasks.kept.clear();
        self.tasks.loaded = false;
        self.tasks.problem = None;
        self.tasks_changed();
    }

    unsafe fn tasks_save(&mut self) -> bool {
        // (what is being taken away is not written back)
        let saved = if matches!(self.leaving, Leaving::No) { schedule::save(&self.folder, &self.tasks.kept, &self.policy) } else { Err(String::new()) };
        if let Err(error) = saved {
            self.tasks.problem = Some(tf("The tasks could not be saved, and none is started: {0}", &[&t(&error)]));
            self.tasks.read_at = std::time::Instant::now();
        }
        self.tasks_changed();
        self.tasks.problem.is_none()
    }

    fn task_is_running(&self, id: u64) -> bool {
        self.tasks.on_screen == Some(id) || self.parked.iter().any(|parked| parked.task == Some(id))
    }

    /// Once a second: the page and the sidebar say how things stand, and the task whose time has come begins. One at a time: a model on this PC reads one prompt at a time, and nine
    /// tasks at nine o'clock would have each other wait. One that waits for the person holds up no other.
    pub(super) unsafe fn tasks_tick(&mut self) {
        let ready = self.tasks_ready();
        self.tasks_changed();
        if !ready || self.onboarding || self.setting_up || !matches!(self.leaving, Leaving::No) {
            return;
        }
        // (the session of a run was taken off the screen for good while it was at work)
        if let Some(id) = self.tasks.on_screen.filter(|_| !self.running) {
            self.tasks.on_screen = None;
            self.mode_given_back();
            self.task_ended(id, How::Stopped);
        }
        let now = schedule::now();
        // (its last run is still at work: this time is let go by)
        let overtaken: Vec<u64> = self.tasks.kept.iter().filter(|task| task.is_due(now) && self.task_is_running(task.id)).map(|task| task.id).collect();
        if !overtaken.is_empty() {
            self.tasks.kept.iter_mut().filter(|task| overtaken.contains(&task.id)).for_each(|task| task.plan(now));
            self.tasks_save();
            return;
        }
        let due = self.tasks.kept.iter().filter(|task| task.is_due(now)).min_by(|one, other| one.next.cmp(&other.next)).map(|task| task.id);
        let Some(id) = self.tasks.asked.first().copied().or(due) else { return };
        let at_work = self.tasks.on_screen.is_some() && self.running && !self.waits_for_person()
            || self.parked.iter().any(|parked| parked.task.is_some() && parked.pending.is_none() && parked.question.is_none() && parked.plan_review.is_none());
        if at_work {
            return;
        }
        if !self.connected {
            // (an engine of this PC that waits for a first word: a task is one)
            let asked_lately = self.tasks.asked_to_connect.is_some_and(|at| at.elapsed() < CONNECT_AGAIN);
            if (self.engine_waits || self.connect_failed) && !asked_lately {
                self.tasks.asked_to_connect = Some(std::time::Instant::now());
                self.connect();
            }
            return;
        }
        self.tasks.asked_to_connect = None;
        self.start_task(id);
    }

    unsafe fn start_task(&mut self, id: u64) {
        self.tasks.asked.retain(|asked| *asked != id);
        let now = schedule::now();
        let Some(task) = self.tasks.kept.iter_mut().find(|task| task.id == id) else { return };
        if task.is_due(now) {
            task.plan(now);
        }
        let there = task.workspace.is_dir();
        task.last = Some(Run { at: schedule::moment(now), session: None, how: if there { How::Started } else { How::NoFolder } });
        let task = task.clone();
        // (kept before it begins: one that could not be would begin again each second)
        if !self.tasks_save() {
            return;
        }
        if !there {
            self.attention_note(&task.name, &tf("This task did not run: its folder {0} is not there.", &[&shown_path(&task.workspace)]));
            return;
        }
        let (agent, events) = self.spawn_agent_in(task.workspace.clone(), Mode::Auto);
        let _ = agent.commands.send(Command::NewSession(task.workspace.clone()));
        let _ = agent.commands.send(Command::Send(task.prompt));
        self.parked.push(Parked {
            path: None,
            workspace: task.workspace,
            title: task.name,
            agent,
            events,
            pending: None,
            question: None,
            plan_review: None,
            partial: String::new(),
            tools_running: HashMap::new(),
            queued: Vec::new(),
            interjected: Vec::new(),
            writing: Vec::new(),
            used: 0,
            window_tokens: self.window_tokens,
            rate: None,
            totals: SessionUsage::default(),
            notices: Vec::new(),
            failed: false,
            todos: Vec::new(),
            goal: None,
            web_seen: false,
            compacting: false,
            running: true,
            // (nobody sent it: what it asks for is marked until it is looked at)
            woken: true,
            waiting: Waiting::default(),
            waiting_taken: std::time::Instant::now(),
            task: Some(id),
            by_itself: true,
        });
        self.tasks_changed();
    }

    /// A session a task began, which the person looks at now, and whose turn has ended: from here it asks as any session of theirs does.
    pub(super) unsafe fn mode_given_back(&mut self) {
        if std::mem::take(&mut self.tasks.by_itself) {
            self.agent.live.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).mode = self.current_mode();
            self.update_status();
        }
    }

    /// The conversation of a task's run has its file: it is named after the task, and the task leads to it.
    pub(super) unsafe fn task_has_session(&mut self, id: u64, path: &Path) {
        let Some(task) = self.tasks.kept.iter_mut().find(|task| task.id == id) else { return };
        if let Some(run) = &mut task.last {
            run.session = Some(path.to_path_buf());
        }
        // (without the name, the list says its first words)
        let _ = session::rename(path, &task.name);
        self.tasks_save();
    }

    pub(super) unsafe fn task_ended(&mut self, id: u64, how: How) {
        if let Some(run) = self.tasks.kept.iter_mut().find(|task| task.id == id).and_then(|task| task.last.as_mut()) {
            run.how = how;
            self.tasks_save();
        }
    }

    /// What every session has going or waiting in the background, as it is now: the one on screen first.
    fn going_on(&self) -> Vec<Going> {
        let mut found = Vec::new();
        let sessions = std::iter::once((None, &self.session_title, &self.agent)).chain(self.parked.iter().filter(|parked| parked.path.is_some()).map(|parked| (parked.path.clone(), &parked.title, &parked.agent)));
        for (session, title, agent) in sessions {
            let title = if title.is_empty() { t("(no title)") } else { title.as_str() };
            let waiting = agent.background.snapshot();
            for command in waiting.commands {
                let time = if command.ended { t("ended").to_string() } else { tf("running for {0}", &[&minutes_words(command.seconds)]) };
                found.push(Going { session: session.clone(), id: command.id, words: command.command, detail: format!("{title}  ·  {time}") });
            }
            for wait in waiting.waits {
                let words = if wait.note == dogmind_agent::background::SERVER_WAIT_NOTE { lang::notice(&wait.note) } else { wait.note };
                found.push(Going { session: session.clone(), id: wait.id, words, detail: format!("{title}  ·  {}", tf("goes on in {0}", &[&minutes_words(wait.in_seconds)])) });
            }
        }
        found.truncate(MOST_GOING);
        found
    }

    /// What the page says of a task under its name.
    fn task_said(&self, task: &Task, now: schedule::Moment) -> Vec<(String, u32)> {
        let folder = task.workspace.file_name().map_or_else(|| task.workspace.display().to_string(), |name| name.to_string_lossy().into_owned());
        let next = task.next.as_deref().filter(|_| task.on && !task.is_due(now)).map(|next| format!("  ·  {}", tf("next {0}", &[&moment_words(next)]))).unwrap_or_default();
        let (state, look) = state_words(task, self.task_is_running(task.id), task.is_due(now) || self.tasks.asked.contains(&task.id));
        vec![(format!("{}{next}  ·  {folder}", when_words(task)), theme::muted()), (state, if look { theme::warn() } else { theme::muted() })]
    }

    /// The sidebar's button says how many there are, and the page, while it is open, what has changed.
    pub(super) unsafe fn tasks_changed(&mut self) {
        let going = self.going_on();
        let count = going.len() + self.tasks.kept.iter().filter(|task| task.on).count();
        set_text_if_changed(self.tasks.button, &if count > 0 { format!("clock|{}", tf("Tasks ({0})", &[&count])) } else { format!("clock|{}", t("Tasks")) });
        self.tasks.going = going;
        if self.panel != Panel::Tasks {
            return;
        }
        let now = schedule::now();
        let mut said: Vec<String> = self.tasks.kept.iter().map(|task| format!("{}\n{}\n{}\n{:?}", task.name, task.on, self.task_said(task, now).iter().map(|(words, _)| words.as_str()).collect::<Vec<_>>().join("\n"), task.last)).collect();
        said.extend(self.tasks.going.iter().map(|going| format!("{}\n{}\n{}", going.id, going.words, going.detail)));
        said.extend(self.tasks.problem.clone());
        if said != self.tasks.said {
            self.tasks.said = said;
            self.tasks_buttons_ready();
            self.layout();
        }
    }

    /// As many buttons as the page has use for, with their words.
    unsafe fn tasks_buttons_ready(&mut self) {
        let (pane, back) = (self.pane, theme::background());
        while self.tasks.task_buttons.len() < self.tasks.kept.len() {
            let id = ID_TASK + self.tasks.task_buttons.len() as isize * 4;
            self.tasks.task_buttons.push(std::array::from_fn(|at| make_button(pane, id + at as isize, "", if at == 0 { ButtonKind::Toggle } else { ButtonKind::Secondary }, back)));
        }
        while self.tasks.going_buttons.len() < self.tasks.going.len() {
            let id = ID_TASK_GOING + self.tasks.going_buttons.len() as isize * 2;
            self.tasks.going_buttons.push(std::array::from_fn(|at| make_button(pane, id + at as isize, "", ButtonKind::Secondary, back)));
        }
        for (task, buttons) in self.tasks.kept.iter().zip(&self.tasks.task_buttons) {
            set_button_style(buttons[0], if task.on { ButtonKind::ToggleOn } else { ButtonKind::Toggle }, back);
            set_text_if_changed(buttons[0], &task.name);
            for (button, words) in buttons[1..].iter().zip(["Run now", "Edit", "Open the last run"]) {
                set_text_if_changed(*button, t(words));
            }
        }
        for buttons in &self.tasks.going_buttons {
            set_text_if_changed(buttons[0], t("Open the session"));
            set_text_if_changed(buttons[1], t("Stop"));
        }
    }

    pub(super) unsafe fn tasks_page_opened(&mut self) {
        self.panel_title = t("Tasks").into();
        self.tasks.form = None;
        self.tasks_ready();
        set_text(self.buttons[0], t("Add a task"));
        self.set_button_kinds(&[ButtonKind::Primary]);
        self.tasks.said.clear();
        self.tasks_changed();
        self.tasks_buttons_ready();
    }

    pub(super) unsafe fn build_tasks_page(&self, form: &mut Form) {
        if let Some(problem) = &self.tasks.problem {
            form.note(problem, theme::bad());
        } else {
            form.note(t("A task starts a session by itself when its time comes, while Dogmind is open or in the tray. One missed while it was closed runs once when you open it again."), theme::muted());
            form.buttons(0, &[self.buttons[0]]);
        }
        let now = schedule::now();
        for (task, buttons) in self.tasks.kept.iter().zip(&self.tasks.task_buttons) {
            let last = task.last.as_ref().and_then(|run| run.session.as_ref()).is_some_and(|session| session.is_file());
            row(form, &task.name, &self.task_said(task, now), Some(buttons[0]), if last { &buttons[1..] } else { &buttons[1..3] });
        }
        if !self.tasks.going.is_empty() {
            form.section(t("Going on in the background"));
            for (going, buttons) in self.tasks.going.iter().zip(&self.tasks.going_buttons) {
                row(form, &going.words, &[(going.detail.clone(), theme::muted())], None, buttons);
            }
        }
        form.note(&self.panel_log, if self.panel_problem { theme::bad() } else { theme::muted() });
    }

    unsafe fn open_task_form(&mut self, id: Option<u64>) {
        if self.tasks.problem.is_some() || !self.tasks.loaded {
            return;
        }
        if id.is_none() && self.tasks.kept.len() >= MOST_TASKS {
            self.problem_in_panel(&tf("There can be {0} tasks. Delete one first.", &[&MOST_TASKS]));
            return;
        }
        let known = id.and_then(|id| self.tasks.kept.iter().find(|task| task.id == id)).cloned();
        self.tasks.form = Some(TaskForm { id, repeat: known.as_ref().map_or(Repeat::Daily, |task| task.repeat), weekday: known.as_ref().map_or(0, |task| task.weekday), sure: false });
        self.set_panel(Panel::TaskEdit);
        let Some(task) = known else { return };
        set_text(self.fields[NAME_FIELD], &task.name);
        set_text(self.tasks.prompt, &task.prompt.replace('\n', "\r\n"));
        set_text(self.fields[FOLDER_FIELD], &task.workspace.display().to_string());
        set_text(self.fields[DAY_FIELD], &match task.repeat {
            Repeat::Once => task.date.map_or(String::new(), |date| date.to_string()),
            Repeat::Monthly => task.day.to_string(),
            _ => String::new(),
        });
        set_text(self.fields[TIME_FIELD], &if task.repeat == Repeat::Hourly { task.minute.to_string() } else { format!("{:02}:{:02}", task.hour, task.minute) });
        self.layout();
    }

    pub(super) unsafe fn task_form_opened(&mut self) {
        let form = self.tasks.form.get_or_insert(TaskForm { id: None, repeat: Repeat::Daily, weekday: 0, sure: false });
        self.panel_title = t(if form.id.is_some() { "Edit the task" } else { "Add a task" }).into();
        let folder = self.workspace.display().to_string();
        for (field, words) in [(self.fields[NAME_FIELD], ""), (self.tasks.prompt, ""), (self.fields[DAY_FIELD], ""), (self.fields[TIME_FIELD], "09:00"), (self.fields[FOLDER_FIELD], &folder)] {
            set_text(field, words);
        }
        for (at, words) in ["Save", "Cancel", "Delete", "Browse..."].iter().enumerate() {
            set_text(self.buttons[at], t(words));
        }
        self.set_button_kinds(&[ButtonKind::Primary, ButtonKind::Secondary, ButtonKind::Danger, ButtonKind::Secondary]);
        self.task_choices_shown();
    }

    /// The words on the two choices of the form, and what its fields say while they are empty.
    unsafe fn task_choices_shown(&self) {
        let Some(form) = &self.tasks.form else { return };
        set_text(self.tasks.repeat, t(REPEATS.iter().find(|(repeat, _)| *repeat == form.repeat).map_or("", |(_, name)| name)));
        set_text(self.tasks.weekday, t(WEEKDAYS[form.weekday as usize % 7]));
        field_cue(self.fields[DAY_FIELD], if form.repeat == Repeat::Once { "2026-12-31" } else { "1" });
        field_cue(self.fields[TIME_FIELD], if form.repeat == Repeat::Hourly { "0" } else { "09:00" });
    }

    pub(super) unsafe fn build_task_form(&self, form: &mut Form) {
        let Some(asked) = &self.tasks.form else { return };
        form.field(t("Name"), self.fields[NAME_FIELD]);
        form.area(t("What to do"), self.tasks.prompt, PROMPT_LINES);
        form.field_with_button(t("Folder"), self.fields[FOLDER_FIELD], self.buttons[3]);
        form.select(t("How often"), self.tasks.repeat);
        match asked.repeat {
            Repeat::Once => form.field(t("Date"), self.fields[DAY_FIELD]),
            Repeat::Weekly => form.select(t("Day of the week"), self.tasks.weekday),
            Repeat::Monthly => form.field(t("Day of the month"), self.fields[DAY_FIELD]),
            _ => {}
        }
        form.field(t(if asked.repeat == Repeat::Hourly { "Minutes past the hour" } else { "Time" }), self.fields[TIME_FIELD]);
        form.note(t("It runs in Auto, whatever \"When to ask\" is set to. What Auto still asks about, such as a command that needs the network, waits for you."), theme::muted());
        form.buttons(0, if asked.id.is_some() { &self.buttons[..3] } else { &self.buttons[..2] });
        form.note(&self.panel_log, if self.panel_problem { theme::bad() } else { theme::muted() });
    }

    /// The task the form describes, or what is wrong with it.
    unsafe fn task_from_form(&self, form: &TaskForm) -> Result<Task, &'static str> {
        let prompt = normalized_newlines(&get_text(self.tasks.prompt)).trim().to_string();
        if prompt.is_empty() {
            return Err("Write what the task is to do.");
        }
        let name = get_text(self.fields[NAME_FIELD]).trim().to_string();
        let name = if name.is_empty() { prompt.lines().next().unwrap_or("").chars().take(40).collect() } else { name };
        let workspace = PathBuf::from(get_text(self.fields[FOLDER_FIELD]).trim().trim_matches('"'));
        if !workspace.is_absolute() || !workspace.is_dir() {
            return Err("That folder is not there.");
        }
        let (day, time) = (get_text(self.fields[DAY_FIELD]), get_text(self.fields[TIME_FIELD]));
        let (hour, minute) = match form.repeat {
            Repeat::Hourly => (0, schedule::parse_number(&time, 0, 59).ok_or("Write the minutes as a number from 0 to 59.")?),
            _ => schedule::parse_time(&time).ok_or("Write the time like 9:00 or 21:30.")?,
        };
        let known = form.id.and_then(|id| self.tasks.kept.iter().find(|task| task.id == id));
        let mut task = Task {
            id: form.id.unwrap_or_else(|| schedule::new_id(&self.tasks.kept)),
            name, prompt, workspace,
            repeat: form.repeat,
            date: if form.repeat == Repeat::Once { Some(NaiveDay::parse(&day, schedule::now().date()).ok_or("Write the date like 2026-12-31 or 12/31.")?) } else { None },
            weekday: form.weekday,
            day: if form.repeat == Repeat::Monthly { schedule::parse_number(&day, 1, 31).ok_or("Write the day as a number from 1 to 31.")? } else { 1 },
            hour, minute,
            on: true,
            next: None,
            last: known.and_then(|task| task.last.clone()),
        };
        task.plan(schedule::now());
        if !task.on {
            return Err("That time has already gone by.");
        }
        // (one that was off and is changed stays off)
        if known.is_some_and(|known| !known.on && known.repeat != Repeat::Once) {
            task.on = false;
            task.next = None;
        }
        Ok(task)
    }

    pub(super) unsafe fn task_form_button(&mut self, at: usize) {
        // (nothing is written over tasks that are not read: conversations may have been locked, and opened again, behind the form)
        if matches!(at, 0 | 2) && !self.tasks_ready() {
            self.set_panel(Panel::Tasks);
            return;
        }
        match at {
            0 => {
                let Some(form) = &self.tasks.form else { return };
                match self.task_from_form(form) {
                    Ok(task) => {
                        match self.tasks.kept.iter_mut().find(|known| known.id == task.id) {
                            Some(known) => *known = task,
                            None => self.tasks.kept.push(task),
                        }
                        self.tasks_save();
                        self.set_panel(Panel::Tasks);
                    }
                    Err(why) => self.problem_in_panel(t(why)),
                }
            }
            1 => self.set_panel(Panel::Tasks),
            2 => {
                let Some(form) = &mut self.tasks.form else { return };
                if !std::mem::replace(&mut form.sure, true) {
                    set_text(self.buttons[2], t("Press again to delete"));
                    self.layout();
                    return;
                }
                let id = form.id;
                self.tasks.kept.retain(|task| Some(task.id) != id);
                self.tasks.asked.retain(|asked| Some(*asked) != id);
                self.tasks_save();
                self.set_panel(Panel::Tasks);
            }
            _ => {
                if let Some(folder) = self.browse_folder() {
                    set_text(self.fields[FOLDER_FIELD], &folder.display().to_string());
                }
            }
        }
    }

    pub(super) unsafe fn tasks_page_button(&mut self, at: usize) {
        if at == 0 {
            self.open_task_form(None);
        }
    }

    /// A press on what is the page's own. False: it is not.
    pub(super) unsafe fn tasks_command(&mut self, id: isize) -> bool {
        match id {
            ID_TASKS => self.set_panel(Panel::Tasks),
            ID_TASK_REPEAT => {
                let chosen = self.tasks.form.as_ref().and_then(|form| REPEATS.iter().position(|(repeat, _)| *repeat == form.repeat)).unwrap_or(0);
                self.choices(self.tasks.repeat, M_TASK_REPEAT, &REPEATS.map(|(_, name)| name), chosen);
            }
            ID_TASK_WEEKDAY => {
                let chosen = self.tasks.form.as_ref().map_or(0, |form| form.weekday as usize);
                self.choices(self.tasks.weekday, M_TASK_WEEKDAY, &WEEKDAYS, chosen);
            }
            _ if (ID_TASK..ID_TASK + self.tasks.task_buttons.len() as isize * 4).contains(&id) => {
                let (at, does) = (((id - ID_TASK) / 4) as usize, (id - ID_TASK) % 4);
                let Some(task) = self.tasks.kept.get(at).cloned() else { return true };
                match does {
                    0 => self.task_switched(at),
                    1 if self.task_is_running(task.id) || self.tasks.asked.contains(&task.id) => {}
                    1 => {
                        self.tasks.asked.push(task.id);
                        self.tasks_tick();
                    }
                    2 => self.open_task_form(Some(task.id)),
                    _ => {
                        if let Some(session) = task.last.and_then(|run| run.session).filter(|session| session.is_file()) {
                            self.open_session(session);
                        }
                    }
                }
            }
            _ if (ID_TASK_GOING..ID_TASK_GOING + self.tasks.going_buttons.len() as isize * 2).contains(&id) => {
                let Some(going) = self.tasks.going.get(((id - ID_TASK_GOING) / 2) as usize) else { return true };
                let (session, what) = (going.session.clone(), going.id.clone());
                match ((id - ID_TASK_GOING) % 2, session) {
                    (0, Some(session)) => self.open_session(session),
                    (0, None) => self.set_panel(Panel::Chat),
                    (_, session) => self.stop_going(session, &what),
                }
            }
            _ => return false,
        }
        true
    }

    /// A task is turned on or off. One whose only time has gone by asks for another.
    unsafe fn task_switched(&mut self, at: usize) {
        if self.tasks.problem.is_some() {
            return;
        }
        let task = &mut self.tasks.kept[at];
        let (id, on) = (task.id, !task.on);
        task.on = on;
        task.plan(schedule::now());
        if on && !task.on {
            self.open_task_form(Some(id));
            self.problem_in_panel(t("That time has already gone by."));
            return;
        }
        self.tasks_save();
    }

    /// One command or wait is ended by the person: it wakes nothing. A session out of sight with nothing left to wait for goes, as it does when it says so itself.
    unsafe fn stop_going(&mut self, session: Option<PathBuf>, id: &str) {
        match session {
            None => self.stop_waiting(id),
            Some(path) => {
                if let Some(at) = self.parked.iter().position(|parked| parked.path.as_ref() == Some(&path)) {
                    let parked = &mut self.parked[at];
                    parked.agent.background.stop(id);
                    parked.waiting = parked.agent.background.snapshot();
                    parked.waiting_taken = std::time::Instant::now();
                    if !parked.running && parked.waiting.is_empty() {
                        let parked = self.parked.remove(at);
                        let _ = parked.agent.commands.send(Command::Quit);
                    }
                    InvalidateRect(self.side, std::ptr::null(), 0);
                }
            }
        }
        self.tasks_changed();
    }

    /// A choice from one of the form's two menus. False: it is not one of them.
    pub(super) unsafe fn tasks_menu(&mut self, id: usize) -> bool {
        let Some(form) = &mut self.tasks.form else { return false };
        if let Some(weekday) = id.checked_sub(M_TASK_WEEKDAY).filter(|at| *at < WEEKDAYS.len()) {
            form.weekday = weekday as u32;
        } else if let Some((repeat, _)) = id.checked_sub(M_TASK_REPEAT).and_then(|at| REPEATS.get(at)) {
            let was = std::mem::replace(&mut form.repeat, *repeat);
            // (a time stands for a minute after "every hour", and a minute for no time)
            if (was == Repeat::Hourly) != (*repeat == Repeat::Hourly) {
                set_text(self.fields[TIME_FIELD], if *repeat == Repeat::Hourly { "0" } else { "09:00" });
            }
            if was != *repeat {
                set_text(self.fields[DAY_FIELD], "");
            }
        } else {
            return false;
        }
        self.task_choices_shown();
        self.layout();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_says_when_it_runs_and_how_its_last_run_went() {
        let mut task = Task { id: 1, name: "a".into(), prompt: "b".into(), workspace: "C:/w".into(), repeat: Repeat::Weekly, date: None, weekday: 6, day: 31, hour: 9, minute: 5, on: true, next: None, last: None };
        assert_eq!(when_words(&task), tf("Every {0} at {1}", &[&t("Sunday"), &"09:05"]));
        task.repeat = Repeat::Hourly;
        assert_eq!(when_words(&task), tf("Every hour, at minute {0}", &[&5]));
        assert_eq!(state_words(&task, false, false), (t("Has not run yet").to_string(), false));
        assert_eq!(state_words(&task, true, true).0, t("Running now"));
        for (how, look) in [(How::Done, false), (How::Failed, true), (How::Stopped, true), (How::Started, true), (How::NoFolder, true)] {
            task.last = Some(Run { at: "2026-01-02T09:05".into(), session: None, how });
            let (words, looks) = state_words(&task, false, false);
            assert!(words.contains("1/2 09:05") && looks == look, "{words}");
        }
    }

    #[test]
    fn what_the_form_offers_has_its_japanese() {
        for word in REPEATS.iter().map(|(_, name)| *name).chain(WEEKDAYS) {
            assert!(lang::has_japanese(word), "{word}");
        }
    }
}
