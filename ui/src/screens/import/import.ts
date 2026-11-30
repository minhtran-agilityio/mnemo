// The Import bookmarks page (#29, LIB-03), reached from Bookmarks at #/import. Four steps, as in
// the prototype: pick a file, check what it holds, import, done. The first step has two sources
// (ticket 204): a file (a browser export, a text file, or a links.jsonl of the bookmark-places list), or
// that list read from GitHub by the core through the local gh command, from a repo name the owner
// saves once. The GitHub source is off until a repo name is saved. The core does every read.
//
// The core reads the file and does all the work; this page only shows the core's answers and
// sends the owner's choices. Check stores nothing: Cancel or "Choose another file" goes back with
// nothing imported. Import stores the new links at once; with summaries, they are then made as
// background work, and the progress line follows the core's `import-changed` events. Pause and
// Continue act on this import only; "Stop here" ends it (the owner's answer, 2026-11-27). An
// import left open by a Quit shows as paused when the page opens. Every part comes from
// ui/src/ds; import.css lays them out. All text goes in as text.
import {
  buildBanner,
  buildText,
  createButton,
  createCheckbox,
  createChoiceList,
  createConfirmDialog,
  createField,
  createImportProgress,
  createImportSummary,
  createPageHeader,
  createStepIndicator,
  createTextInput,
  type ImportProgressOptions,
  setImportProgress,
} from "../../ds";
import {
  errorMessage,
  type ImportPreview,
  type ImportStatus,
} from "../../shared/api";
import {
  doneText,
  droppedLine,
  ended,
  fetchLine,
  foundLine,
  GITHUB_TEXT,
  newer,
  PAGE_CONTEXT,
  PAGE_TITLE,
  PICK_TEXT,
  REPO_HINT,
  REPO_LABEL,
  repoSavedText,
  retryText,
  SOURCE_CHOICES,
  SOURCE_LEGEND,
  type Source,
  STEPS,
  type Step,
  stateText,
  stepOf,
  waitText,
} from "./import-logic";

/** The calls the page makes; main.ts passes the typed client from shared/api. */
export interface ImportDeps {
  pickImportFile(): Promise<string | null>;
  previewImport(path: string): Promise<ImportPreview>;
  startImport(path: string, withSummaries: boolean): Promise<ImportStatus>;
  /** The repo name saved for the GitHub list, or null while it is off. */
  getPlacesRepo(): Promise<string | null>;
  setPlacesRepo(repo: string | null): Promise<string | null>;
  /** Reads the GitHub list through gh and counts what an import would do. Stores nothing. */
  previewPlaces(): Promise<ImportPreview>;
  startPlaces(withSummaries: boolean): Promise<ImportStatus>;
  getImport(): Promise<ImportStatus | null>;
  pauseImport(id: string): Promise<ImportStatus>;
  continueImport(id: string): Promise<ImportStatus>;
  stopImport(id: string): Promise<ImportStatus>;
  onImportChanged(handler: (s: ImportStatus) => void): Promise<() => void>;
  /** Opens the Bookmarks page. */
  backToBookmarks(): void;
}

/** What the owner picked to import: a file, or the GitHub list. */
type From = { kind: "file"; path: string } | { kind: "github" };

/** What the page shows. The one place it keeps its state. */
type View =
  | { kind: "loading" }
  | {
      kind: "pick";
      error: string | null;
      /** A problem with the repo name the owner tried to save. */
      repoError?: string | null;
      busy: boolean;
    }
  | {
      kind: "check";
      from: From;
      fileName: string;
      preview: ImportPreview | null;
      error: string | null;
      busy: boolean;
    }
  | { kind: "import" }
  | { kind: "done" };

/** The base name of a picked path, for the check step while the core reads the file. */
export function baseName(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

/** The progress line's options for an import that runs or is paused. */
export function progressOptions(
  s: ImportStatus,
  pending: boolean,
): ImportProgressOptions {
  const total = s.done + s.waiting + s.failed;
  const state: ImportProgressOptions["state"] =
    s.state === "paused"
      ? "paused"
      : s.waitReason || s.retry
        ? "waiting"
        : "running";
  // A wait after a fault is said as plainly as a wait for AI (rule 1, honest failure).
  const reason =
    s.state === "paused"
      ? stateText(s)
      : s.waitReason
        ? waitText(s.waitReason)
        : s.retry
          ? retryText(s.retry)
          : undefined;
  return {
    fileName: s.fileName,
    done: s.done,
    waiting: s.waiting,
    failed: s.failed,
    total,
    state,
    reason,
    pending,
  };
}

/** Fills `container` with the Import page. Returns a function that cleans up on leave. */
export function renderImport(
  container: HTMLElement,
  deps: ImportDeps,
): () => void {
  const doc = container.ownerDocument;
  let left = false;
  let unlisten: (() => void) | null = null;
  let view: View = { kind: "loading" };
  let status: ImportStatus | null = null;
  /** A Pause, Continue or Stop call is going. */
  let pending = false;
  let withSummaries = true;
  let progress: HTMLElement | null = null;
  /** The source chosen on the first step, the saved repo name, and the text typed in its field. */
  let source: Source = "file";
  let repo: string | null = null;
  let repoDraft = "";
  /** Set once the owner types in the repo field or saves it: a late load of the saved name then
   * must not replace what they did. */
  let repoTouched = false;
  /** The Save repo call is going. */
  let repoBusy = false;

  const back = createButton(doc, {
    label: "Back to Bookmarks",
    variant: "ghost",
    onClick: () => deps.backToBookmarks(),
  });
  const header = createPageHeader({
    doc,
    title: PAGE_TITLE,
    context: PAGE_CONTEXT,
    actions: [back],
  });
  const steps = doc.createElement("div");
  steps.className = "import-steps";
  const body = doc.createElement("div");
  body.className = "import-body";
  const notice = doc.createElement("div");
  notice.className = "import-notice";
  notice.setAttribute("aria-live", "polite");
  container.replaceChildren(header, steps, notice, body);

  function showProblem(message: string | null): void {
    notice.replaceChildren(
      ...(message ? [buildBanner({ tone: "bad", message })] : []),
    );
  }

  function setView(next: View): void {
    view = next;
    progress = null;
    render();
  }

  function stepNow(): Step {
    switch (view.kind) {
      case "loading":
      case "pick":
        return 0;
      case "check":
        return 1;
      default:
        return status ? stepOf(status) : 0;
    }
  }

  function render(): void {
    steps.replaceChildren(
      createStepIndicator(doc, {
        label: "Import steps",
        steps: STEPS,
        current: stepNow() + 1,
      }),
    );
    switch (view.kind) {
      case "loading":
        body.replaceChildren(
          buildText(doc, { content: "Loading…", tone: "muted" }),
        );
        return;
      case "pick":
        body.replaceChildren(pickStep(view));
        return;
      case "check":
        body.replaceChildren(checkStep(view));
        return;
      case "import":
        renderProgress();
        return;
      case "done":
        body.replaceChildren(doneStep());
        return;
    }
  }

  function pickStep(v: Extract<View, { kind: "pick" }>): HTMLElement {
    const box = doc.createElement("div");
    box.className = "import-pick";
    const sources = createChoiceList(doc, {
      legend: SOURCE_LEGEND,
      name: "import-source",
      choices: SOURCE_CHOICES,
      value: source,
      disabled: v.busy || repoBusy,
      onChange: (value) => {
        source = value;
        setView({ kind: "pick", error: null, busy: false });
      },
    });
    box.append(sources.element);
    if (source === "github") box.append(...githubPart(v));
    else box.append(...filePart(v));
    if (v.error) box.append(buildBanner({ tone: "bad", message: v.error }));
    return box;
  }

  /** The file source: what to pick, and the button that asks for the file. */
  function filePart(v: Extract<View, { kind: "pick" }>): HTMLElement[] {
    const choose = createButton(doc, {
      label: "Choose a file",
      variant: "primary",
      busy: v.busy,
      disabled: v.busy,
      onClick: () => choose_file(),
    });
    return [buildText(doc, { content: PICK_TEXT }), choose];
  }

  /** The GitHub source: the repo name field with Save repo, and Read from GitHub. */
  function githubPart(v: Extract<View, { kind: "pick" }>): HTMLElement[] {
    const input = createTextInput(doc, { value: repoDraft });
    input.addEventListener("input", () => {
      repoDraft = input.value;
      repoTouched = true;
    });
    input.disabled = repoBusy || v.busy;
    const save = createButton(doc, {
      label: "Save repo",
      busy: repoBusy,
      disabled: repoBusy || v.busy,
      onClick: () => saveRepo(),
    });
    const field = createField(doc, {
      label: REPO_LABEL,
      control: input,
      hint: REPO_HINT,
      error: v.repoError ?? undefined,
      action: save,
    });
    const read = createButton(doc, {
      label: "Read from GitHub",
      variant: "primary",
      busy: v.busy,
      disabled: repo === null || v.busy || repoBusy,
      onClick: () => readGithub(),
    });
    return [
      buildText(doc, { content: GITHUB_TEXT }),
      field,
      buildText(doc, { content: repoSavedText(repo), tone: "muted" }),
      read,
    ];
  }

  function checkStep(v: Extract<View, { kind: "check" }>): HTMLElement {
    const check = createCheckbox(doc, {
      label:
        "Import without summaries (links are saved as link only; use “Summarize later” on a card)",
      checked: !withSummaries,
      disabled: v.busy,
      onChange: (on) => {
        withSummaries = !on;
        showFetch();
      },
    });
    // How many pages will be fetched and summarized (issue 230 item 10); it follows the box above.
    const fetchNote = buildText(doc, { content: "", tone: "muted" });
    fetchNote.dataset.fetchLine = "";
    const showFetch = () => {
      const text = v.preview ? fetchLine(v.preview.toAdd, withSummaries) : null;
      fetchNote.textContent = text ?? "";
      fetchNote.hidden = text === null;
    };
    showFetch();
    const cancel = () => setView({ kind: "pick", error: null, busy: false });
    // Another source or file: back to the first step for the GitHub list, the file picker again
    // for a file.
    const another = () => (v.from.kind === "file" ? choose_file() : cancel());
    if (v.preview === null && v.error === null) {
      return createImportSummary(doc, {
        fileName: v.fileName,
        state: "loading",
        onCancel: cancel,
      });
    }
    if (v.error !== null || v.preview === null) {
      return createImportSummary(doc, {
        fileName: v.fileName,
        state: "error",
        error: v.error ?? undefined,
        onChooseAnother: another,
        onCancel: cancel,
      });
    }
    const p = v.preview;
    // The count found comes first, as in the prototype; the summary part holds the rest.
    const box = doc.createElement("div");
    box.className = "import-check";
    box.append(buildText(doc, { content: foundLine(p) }));
    const dropped = droppedLine(p.tagsDropped);
    if (dropped)
      box.append(buildText(doc, { content: dropped, tone: "muted" }));
    box.append(fetchNote);
    box.append(
      createImportSummary(doc, {
        fileName: p.fileName,
        state: "ready",
        counts: {
          toAdd: p.toAdd,
          repeats: p.repeatsInFile,
          saved: p.alreadySaved,
          notLinks: p.notLinks,
        },
        slot: check.label,
        onImport: () => begin(v.from),
        onChooseAnother: another,
        onCancel: cancel,
      }),
    );
    return box;
  }

  function renderProgress(): void {
    if (!status) return;
    const options: ImportProgressOptions = {
      ...progressOptions(status, pending),
      onPause: () => act(deps.pauseImport),
      onContinue: () => act(deps.continueImport),
      onStop: () => confirmStop(),
    };
    if (progress) {
      setImportProgress(progress, options);
      return;
    }
    progress = createImportProgress(doc, options);
    body.replaceChildren(progress);
  }

  function doneStep(): HTMLElement {
    const box = doc.createElement("div");
    box.className = "import-done";
    if (status) box.append(buildText(doc, { content: doneText(status) }));
    if (status)
      box.append(buildText(doc, { content: stateText(status), tone: "muted" }));
    const again = createButton(doc, {
      label: "Import again",
      onClick: () => setView({ kind: "pick", error: null, busy: false }),
    });
    const open = createButton(doc, {
      label: "Back to Bookmarks",
      variant: "primary",
      onClick: () => deps.backToBookmarks(),
    });
    const actions = doc.createElement("div");
    actions.className = "import-actions";
    actions.append(again, open);
    box.append(actions);
    return box;
  }

  /** Shows the Check step for `from` and has the core read it and count what it holds. */
  function check(from: From, fileName: string): Promise<void> {
    const shown: View = {
      kind: "check",
      from,
      fileName,
      preview: null,
      error: null,
      busy: false,
    };
    setView(shown);
    const reading =
      from.kind === "file"
        ? deps.previewImport(from.path)
        : deps.previewPlaces();
    return reading.then(
      (preview) => {
        if (left || view.kind !== "check" || view.from !== from) return;
        setView({
          ...view,
          preview,
          fileName:
            from.kind === "github"
              ? `${preview.fileName} on GitHub`
              : preview.fileName,
        });
      },
      (error: unknown) => {
        if (left || view.kind !== "check" || view.from !== from) return;
        setView({
          ...view,
          error: `${errorMessage(error)} Nothing was imported.`,
        });
      },
    );
  }

  /** Asks for a file, then has the core read it and count what it holds. */
  function choose_file(): void {
    if (view.kind === "pick") setView({ ...view, busy: true, error: null });
    showProblem(null);
    deps
      .pickImportFile()
      .then((path) => {
        if (left) return;
        if (path === null) {
          // The owner closed the dialog: stay where they were.
          if (view.kind === "pick") setView({ ...view, busy: false });
          return;
        }
        return check({ kind: "file", path }, baseName(path));
      })
      .catch((error: unknown) => {
        if (left) return;
        setView({
          kind: "pick",
          busy: false,
          error: `Mnemo could not open the file picker. ${errorMessage(error)}`,
        });
      });
  }

  /** Reads the GitHub list through gh (the core does it) and shows what it holds. */
  function readGithub(): void {
    showProblem(null);
    void check({ kind: "github" }, "links.jsonl on GitHub");
  }

  /** Saves the repo name in the field; a blank name turns the GitHub source off. */
  function saveRepo(): void {
    if (repoBusy) return;
    repoBusy = true;
    repoTouched = true;
    showProblem(null);
    setView({ kind: "pick", error: null, busy: false });
    deps
      .setPlacesRepo(repoDraft.trim() === "" ? null : repoDraft.trim())
      .then((saved) => {
        if (left) return;
        repoBusy = false;
        repo = saved;
        repoDraft = saved ?? "";
        setView({ kind: "pick", error: null, busy: false });
      })
      .catch((error: unknown) => {
        if (left) return;
        repoBusy = false;
        setView({
          kind: "pick",
          error: null,
          repoError: errorMessage(error),
          busy: false,
        });
      });
  }

  /** Imports what was checked. */
  function begin(from: From): void {
    if (view.kind !== "check" || view.busy) return;
    setView({ ...view, busy: true });
    const starting =
      from.kind === "file"
        ? deps.startImport(from.path, withSummaries)
        : deps.startPlaces(withSummaries);
    starting
      .then((s) => {
        if (left) return;
        show(s);
      })
      .catch((error: unknown) => {
        if (left || view.kind !== "check") return;
        setView({ ...view, busy: false });
        showProblem(`The import did not start. ${errorMessage(error)}`);
      });
  }

  /** "Stop here" cannot be undone, so the owner confirms it first. */
  function confirmStop(): void {
    if (!status || pending) return;
    const opener =
      doc.activeElement instanceof HTMLElement ? doc.activeElement : null;
    const waiting = status.waiting;
    createConfirmDialog({
      doc,
      title: "Stop this import here?",
      message:
        "It cannot be undone. The links are kept; the ones without a summary stay link only, and you can use “Summarize later” on a card.",
      lose: [
        `Summaries for the ${waiting} ${waiting === 1 ? "link" : "links"} still waiting`,
      ],
      keepLabel: "Keep importing",
      confirmLabel: "Stop here",
      onConfirm: () => act(deps.stopImport),
    }).open(opener);
  }

  /** Pause, Continue or Stop here on the shown import. */
  function act(call: (id: string) => Promise<ImportStatus>): void {
    if (!status || pending) return;
    pending = true;
    renderProgress();
    showProblem(null);
    call(status.id)
      .then((s) => {
        if (left) return;
        pending = false;
        show(s);
      })
      .catch((error: unknown) => {
        if (left) return;
        pending = false;
        renderProgress();
        showProblem(errorMessage(error));
      });
  }

  /** Shows an import the core sent: its progress, or Done once it ended. */
  function show(next: ImportStatus): void {
    status = newer(status, next);
    const s = status;
    if (ended(s)) {
      if (view.kind !== "done") setView({ kind: "done" });
      else render();
      return;
    }
    if (view.kind !== "import") setView({ kind: "import" });
    else renderProgress();
  }

  deps
    .onImportChanged((s) => {
      if (left) return;
      // Only the import this page shows. A new import comes in through the reply to Import,
      // so a late event of an import that ended (after Stop here) never replaces it.
      if (view.kind !== "import" && view.kind !== "done") return;
      if (status && s.id !== status.id) return;
      show(s);
    })
    .then((stop) => {
      if (left) stop();
      else unlisten = stop;
    })
    .catch((error: unknown) => {
      if (!left)
        showProblem(
          `Mnemo will not show live progress. ${errorMessage(error)}`,
        );
    });

  // The saved repo name decides whether the GitHub source can be read. A failed read leaves it
  // off and says so on the page (honest failure).
  deps
    .getPlacesRepo()
    .then((saved) => {
      if (left || repoTouched) return;
      repo = saved;
      repoDraft = saved ?? "";
      if (view.kind === "pick") render();
    })
    .catch((error: unknown) => {
      if (!left)
        showProblem(
          `Mnemo could not read the saved GitHub repo. ${errorMessage(error)}`,
        );
    });

  deps
    .getImport()
    .then((s) => {
      if (left) return;
      // An unfinished import (also one a Quit left paused) opens on its progress.
      if (s && !ended(s)) show(s);
      else setView({ kind: "pick", error: null, busy: false });
    })
    .catch((error: unknown) => {
      if (left) return;
      setView({ kind: "pick", error: null, busy: false });
      showProblem(
        `Mnemo could not read the last import. ${errorMessage(error)}`,
      );
    });

  render();
  return () => {
    left = true;
    unlisten?.();
  };
}
