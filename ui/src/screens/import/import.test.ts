// @vitest-environment happy-dom
import { describe, expect, it, vi } from "vitest";
import type { ImportPreview, ImportStatus } from "../../shared/api";
import {
  baseName,
  type ImportDeps,
  progressOptions,
  renderImport,
} from "./import";

const preview: ImportPreview = {
  fileName: "bookmarks.html",
  found: 55,
  toAdd: 50,
  repeatsInFile: 3,
  alreadySaved: 0,
  notLinks: 2,
  tagsDropped: 0,
};

function status(over: Partial<ImportStatus> = {}): ImportStatus {
  return {
    id: "imp-1",
    createdAt: "2026-01-01T00:00:00Z",
    updatedAt: "2026-01-01T00:00:00Z",
    fileName: "bookmarks.html",
    state: "running",
    pausedBy: null,
    withSummaries: true,
    found: 55,
    added: 50,
    repeatsInFile: 3,
    alreadySaved: 0,
    notLinks: 2,
    tagsDropped: 0,
    done: 0,
    waiting: 50,
    failed: 0,
    waitReason: null,
    removed: 0,
    maxRuns: 2,
    retry: null,
    ...over,
  };
}

/** Fake calls; `emit` sends an import-changed event to the page. */
function setup(over: Partial<ImportDeps> = {}) {
  let handler: ((s: ImportStatus) => void) | null = null;
  const deps: ImportDeps = {
    pickImportFile: vi.fn(async () => "/mock/folder/bookmarks.html"),
    previewImport: vi.fn(async () => preview),
    startImport: vi.fn(async (_p: string, withSummaries: boolean) =>
      status({ withSummaries }),
    ),
    getPlacesRepo: vi.fn(async () => null),
    setPlacesRepo: vi.fn(async (repo: string | null) => repo),
    previewPlaces: vi.fn(async () => ({
      ...preview,
      fileName: "links.jsonl",
      found: 9,
      toAdd: 5,
      repeatsInFile: 0,
      notLinks: 4,
      tagsDropped: 2,
    })),
    startPlaces: vi.fn(async (withSummaries: boolean) =>
      status({ withSummaries, fileName: "links.jsonl" }),
    ),
    getImport: vi.fn(async () => null),
    pauseImport: vi.fn(async () =>
      status({ state: "paused", pausedBy: "owner" }),
    ),
    continueImport: vi.fn(async () => status()),
    stopImport: vi.fn(async () => status({ state: "stopped", waiting: 0 })),
    onImportChanged: vi.fn(async (h: (s: ImportStatus) => void) => {
      handler = h;
      return () => {
        handler = null;
      };
    }),
    backToBookmarks: vi.fn(),
    ...over,
  };
  const container = document.createElement("div");
  document.body.replaceChildren(container);
  const leave = renderImport(container, deps);
  return {
    deps,
    container,
    leave,
    emit: (s: ImportStatus) => handler?.(s),
  };
}

const settle = () => new Promise((r) => setTimeout(r, 0));

function button(container: HTMLElement, text: string): HTMLButtonElement {
  const found = [...container.querySelectorAll("button")].find(
    (b) => b.textContent?.trim() === text,
  );
  if (!found)
    throw new Error(`no button "${text}" in: ${container.textContent}`);
  return found;
}

function hasButton(container: HTMLElement, text: string): boolean {
  return [...container.querySelectorAll("button")].some(
    (b) => b.textContent?.trim() === text,
  );
}

function currentStep(container: HTMLElement): string {
  return container.querySelector('[aria-current="step"]')?.textContent ?? "";
}

describe("Import page", () => {
  it("opens on the pick step with the browser hints and Back to Bookmarks", async () => {
    const { container, deps } = setup();
    await settle();
    expect(container.textContent).toContain("Import bookmarks");
    expect(container.textContent).toContain("Bookmark manager › Export");
    expect(currentStep(container)).toContain("Pick a file");
    button(container, "Back to Bookmarks").click();
    expect(deps.backToBookmarks).toHaveBeenCalled();
  });

  it("the line under the title does not say the list comes from a browser", async () => {
    const { container } = setup();
    await settle();
    const line = container.querySelector(".context")?.textContent ?? "";
    expect(line).toContain("Bring your old pile of links.");
    expect(line.toLowerCase()).not.toContain("browser");
  });

  it("the Check step says how many pages will be fetched and summarized, and follows the summaries box (issue 230 item 10)", async () => {
    const { container, deps } = setup();
    await settle();
    button(container, "Choose a file").click();
    await settle();
    await settle();
    const line = () =>
      container.querySelector("[data-fetch-line]")?.textContent ?? "";
    expect(line()).toBe(
      "Mnemo will fetch and summarize 50 pages, one for each link to add.",
    );
    const box = container.querySelector<HTMLInputElement>(
      'input[type="checkbox"]',
    );
    if (!box) throw new Error("no summaries box");
    box.click();
    expect(line()).toBe(
      "Mnemo will not fetch any page. The 50 links are saved as link only.",
    );
    box.click();
    expect(line()).toContain("fetch and summarize 50 pages");
    expect(deps.startImport).not.toHaveBeenCalled();
  });

  it("the Check step of the GitHub list shows the same count", async () => {
    const { container } = setup({
      getPlacesRepo: vi.fn(async () => "example-owner/example-links"),
    });
    await settle();
    container
      .querySelector<HTMLInputElement>('input[type="radio"][value="github"]')
      ?.click();
    button(container, "Read from GitHub").click();
    await settle();
    await settle();
    expect(container.querySelector("[data-fetch-line]")?.textContent).toContain(
      "fetch and summarize 5 pages",
    );
  });

  it("checks the file before anything is stored and shows its counts", async () => {
    const { container, deps } = setup();
    await settle();
    button(container, "Choose a file").click();
    await settle();
    await settle();
    expect(deps.previewImport).toHaveBeenCalledWith(
      "/mock/folder/bookmarks.html",
    );
    expect(deps.startImport).not.toHaveBeenCalled();
    expect(currentStep(container)).toContain("Check");
    expect(container.textContent).toContain("bookmarks.html");
    // The count found comes first, as the ticket and the prototype ask.
    expect(container.textContent).toContain(
      "55 entries found in bookmarks.html",
    );
    const text = container.textContent ?? "";
    expect(text.indexOf("55 entries found")).toBeLessThan(
      text.indexOf("Links to add"),
    );
    expect(hasButton(container, "Import 50 links")).toBe(true);
  });

  it("Cancel at Check goes back with nothing imported", async () => {
    const { container, deps } = setup();
    await settle();
    button(container, "Choose a file").click();
    await settle();
    await settle();
    button(container, "Cancel").click();
    await settle();
    expect(deps.startImport).not.toHaveBeenCalled();
    expect(currentStep(container)).toContain("Pick a file");
  });

  it("imports with summaries, or as link only when the box is ticked", async () => {
    const one = setup();
    await settle();
    button(one.container, "Choose a file").click();
    await settle();
    await settle();
    button(one.container, "Import 50 links").click();
    await settle();
    expect(one.deps.startImport).toHaveBeenCalledWith(
      "/mock/folder/bookmarks.html",
      true,
    );
    expect(currentStep(one.container)).toContain("Import");
    one.leave();

    const two = setup();
    await settle();
    button(two.container, "Choose a file").click();
    await settle();
    await settle();
    const box = two.container.querySelector<HTMLInputElement>(
      'input[type="checkbox"]',
    );
    if (!box) throw new Error("no checkbox");
    box.click();
    button(two.container, "Import 50 links").click();
    await settle();
    expect(two.deps.startImport).toHaveBeenCalledWith(
      "/mock/folder/bookmarks.html",
      false,
    );
  });

  it("says why the file could not be read and that nothing was imported", async () => {
    const { container } = setup({
      previewImport: vi.fn(async () => {
        throw {
          code: "invalid_input",
          message: "Mnemo could not read that file. Pick another file.",
        };
      }),
    });
    await settle();
    button(container, "Choose a file").click();
    await settle();
    await settle();
    expect(container.textContent).toContain("Mnemo could not read that file.");
    expect(container.textContent).toContain("Nothing was imported.");
  });

  it("follows progress events and shows Done with the counts at the end", async () => {
    const { container, emit } = setup({
      getImport: vi.fn(async () => status({ done: 3, waiting: 47 })),
    });
    await settle();
    expect(container.textContent).toContain(
      "3 done, 47 waiting, 0 failed of 50",
    );
    emit(status({ done: 20, waiting: 28, failed: 2 }));
    expect(container.textContent).toContain(
      "20 done, 28 waiting, 2 failed of 50",
    );
    // An older event never puts a lower count back.
    emit(status({ done: 10, waiting: 40 }));
    expect(container.textContent).toContain("20 done");
    emit(status({ state: "finished", done: 48, waiting: 0, failed: 2 }));
    expect(currentStep(container)).toContain("Done");
    expect(container.textContent).toContain(
      "Import finished: 48 saved with a summary, 2 saved as link only",
    );
  });

  it("shows the reason while it waits at the usage limit, with Pause", async () => {
    const { container } = setup({
      getImport: vi.fn(async () =>
        status({ done: 2, waiting: 48, waitReason: "limit" }),
      ),
    });
    await settle();
    expect(container.textContent).toContain("Claude is at its usage limit.");
    expect(hasButton(container, "Pause")).toBe(true);
  });

  it("opens an import a Quit left behind as paused with its counts, and Continue resumes it", async () => {
    const { container, deps } = setup({
      getImport: vi.fn(async () =>
        status({
          state: "paused",
          pausedBy: "closed",
          done: 12,
          waiting: 36,
          failed: 2,
        }),
      ),
    });
    await settle();
    expect(container.textContent).toContain("Paused when Mnemo closed.");
    expect(container.textContent).toContain(
      "12 done, 36 waiting, 2 failed of 50",
    );
    button(container, "Continue").click();
    await settle();
    expect(deps.continueImport).toHaveBeenCalledWith("imp-1");
  });

  it("Pause pauses this import, and Stop here ends it on the Done step", async () => {
    const { container, deps } = setup({
      getImport: vi.fn(async () => status()),
    });
    await settle();
    button(container, "Pause").click();
    await settle();
    expect(deps.pauseImport).toHaveBeenCalledWith("imp-1");
    expect(hasButton(container, "Continue")).toBe(true);
    button(container, "Stop here").click();
    await settle();
    // It cannot be undone: nothing stops until the owner confirms.
    expect(deps.stopImport).not.toHaveBeenCalled();
    const dialog = document.querySelector<HTMLElement>("dialog");
    if (!dialog) throw new Error("no confirm dialog");
    button(dialog, "Stop here").click();
    await settle();
    expect(deps.stopImport).toHaveBeenCalledWith("imp-1");
    expect(currentStep(container)).toContain("Done");
    expect(container.textContent).toContain("Import stopped:");
    expect(hasButton(container, "Import again")).toBe(true);
  });

  it("Keep importing in the Stop here confirm stops nothing", async () => {
    const { container, deps } = setup({
      getImport: vi.fn(async () => status()),
    });
    await settle();
    button(container, "Stop here").click();
    const dialog = document.querySelector<HTMLElement>("dialog");
    if (!dialog) throw new Error("no confirm dialog");
    expect(dialog.textContent).toContain("50 links still waiting");
    button(dialog, "Keep importing").click();
    await settle();
    expect(deps.stopImport).not.toHaveBeenCalled();
    expect(hasButton(container, "Pause")).toBe(true);
  });

  it("after Stop here and a new import, a late event of the stopped import never replaces it", async () => {
    const { container, emit } = setup({
      getImport: vi.fn(async () => status({ id: "imp-old" })),
      stopImport: vi.fn(async () =>
        status({ id: "imp-old", state: "stopped", done: 3, waiting: 0 }),
      ),
      startImport: vi.fn(async () =>
        status({ id: "imp-new", done: 0, waiting: 50 }),
      ),
    });
    await settle();
    button(container, "Stop here").click();
    const dialog = document.querySelector<HTMLElement>("dialog");
    if (!dialog) throw new Error("no confirm dialog");
    button(dialog, "Stop here").click();
    await settle();
    button(container, "Import again").click();
    button(container, "Choose a file").click();
    await settle();
    await settle();
    button(container, "Import 50 links").click();
    await settle();
    expect(container.textContent).toContain(
      "0 done, 50 waiting, 0 failed of 50",
    );
    // The stopped import's worker sends its last state late.
    emit(status({ id: "imp-old", state: "stopped", done: 3, waiting: 0 }));
    expect(currentStep(container)).toContain("Import");
    expect(container.textContent).not.toContain("Import stopped:");
    // Events of the shown import still come through.
    emit(status({ id: "imp-new", done: 5, waiting: 45 }));
    expect(container.textContent).toContain("5 done, 45 waiting");
  });

  it("shows a failed Pause as a line and keeps the progress", async () => {
    const { container } = setup({
      getImport: vi.fn(async () => status()),
      pauseImport: vi.fn(async () => {
        throw {
          code: "storage_error",
          message: "Mnemo could not save the import. Nothing was deleted.",
        };
      }),
    });
    await settle();
    button(container, "Pause").click();
    await settle();
    expect(container.textContent).toContain("Mnemo could not save the import.");
    expect(hasButton(container, "Pause")).toBe(true);
  });

  it("stops listening when the page is left", async () => {
    const { leave, emit, container } = setup({
      getImport: vi.fn(async () => status()),
    });
    await settle();
    leave();
    emit(status({ done: 40, waiting: 10 }));
    expect(container.textContent).not.toContain("40 done");
  });
});

describe("Import page helpers", () => {
  it("takes the base name of a picked path", () => {
    expect(baseName("/mock/folder/bookmarks.html")).toBe("bookmarks.html");
    expect(baseName("C:\\mock\\links.txt")).toBe("links.txt");
  });

  it("maps an import to the progress line's state and reason", () => {
    expect(progressOptions(status(), false).state).toBe("running");
    const retrying = progressOptions(
      status({ retry: { reason: "storage" } }),
      false,
    );
    expect(retrying.state).toBe("waiting");
    expect(retrying.reason).toMatch(/could not save the import/);
    const waiting = progressOptions(status({ waitReason: "off" }), false);
    expect(waiting.state).toBe("waiting");
    expect(waiting.reason).toMatch(/AI is off/);
    const paused = progressOptions(
      status({ state: "paused", pausedBy: "owner" }),
      true,
    );
    expect(paused.state).toBe("paused");
    expect(paused.pending).toBe(true);
    expect(
      progressOptions(status({ done: 5, waiting: 40, failed: 5 }), false).total,
    ).toBe(50);
  });
});

describe("Import page: the GitHub list (ticket 204)", () => {
  function chooseGithub(container: HTMLElement): void {
    const radio = container.querySelector<HTMLInputElement>(
      'input[type="radio"][value="github"]',
    );
    if (!radio) throw new Error("no GitHub choice");
    radio.click();
  }
  const repoInput = (c: HTMLElement) => {
    const input = c.querySelector<HTMLInputElement>('input[type="text"]');
    if (!input) throw new Error("no repo field");
    return input;
  };

  it("offers a file and the GitHub list, and starts on the file", async () => {
    const { container } = setup();
    await settle();
    const radios = [
      ...container.querySelectorAll<HTMLInputElement>('input[type="radio"]'),
    ];
    expect(radios.map((r) => r.value)).toEqual(["file", "github"]);
    expect(radios[0]?.checked).toBe(true);
    expect(hasButton(container, "Choose a file")).toBe(true);
    expect(hasButton(container, "Read from GitHub")).toBe(false);
  });

  it("is off by default: Read from GitHub is disabled until a repo name is saved", async () => {
    const { container, deps } = setup();
    await settle();
    chooseGithub(container);
    expect(container.textContent).toContain("never writes to the repo");
    expect(container.textContent).toContain("Off. Save a repo name");
    expect(button(container, "Read from GitHub").disabled).toBe(true);
    button(container, "Read from GitHub").click();
    await settle();
    expect(deps.previewPlaces).not.toHaveBeenCalled();
  });

  it("saves the repo name, then reads from GitHub and shows the counts and the labels left out", async () => {
    const { container, deps } = setup();
    await settle();
    chooseGithub(container);
    repoInput(container).value = " example-owner/example-links ";
    repoInput(container).dispatchEvent(new Event("input"));
    button(container, "Save repo").click();
    await settle();
    expect(deps.setPlacesRepo).toHaveBeenCalledWith(
      "example-owner/example-links",
    );
    expect(container.textContent).toContain(
      "Reading from example-owner/example-links.",
    );
    expect(repoInput(container).value).toBe("example-owner/example-links");
    button(container, "Read from GitHub").click();
    await settle();
    await settle();
    expect(deps.previewPlaces).toHaveBeenCalled();
    expect(deps.startPlaces).not.toHaveBeenCalled();
    expect(currentStep(container)).toContain("Check");
    expect(container.textContent).toContain("9 entries found in links.jsonl");
    expect(container.textContent).toContain("2 labels are left out");
    expect(hasButton(container, "Import 5 links")).toBe(true);
  });

  it("imports the GitHub list with summaries, or as link only when the box is ticked", async () => {
    const { container, deps } = setup({
      getPlacesRepo: vi.fn(async () => "example-owner/example-links"),
    });
    await settle();
    chooseGithub(container);
    button(container, "Read from GitHub").click();
    await settle();
    await settle();
    button(container, "Import 5 links").click();
    await settle();
    expect(deps.startPlaces).toHaveBeenCalledWith(true);
    expect(deps.startImport).not.toHaveBeenCalled();
    expect(currentStep(container)).toContain("Import");
  });

  it("Done after a GitHub import offers Import again, which goes back to the first step", async () => {
    const { container, emit } = setup({
      getPlacesRepo: vi.fn(async () => "example-owner/example-links"),
    });
    await settle();
    chooseGithub(container);
    button(container, "Read from GitHub").click();
    await settle();
    await settle();
    button(container, "Import 5 links").click();
    await settle();
    emit(
      status({
        fileName: "links.jsonl",
        state: "finished",
        done: 5,
        waiting: 0,
        added: 5,
      }),
    );
    expect(currentStep(container)).toContain("Done");
    expect(hasButton(container, "Import again")).toBe(true);
    expect(container.textContent).not.toContain("another file");
    button(container, "Import again").click();
    expect(currentStep(container)).toContain("Pick");
  });

  it("shows one line with the reason when gh fails, and that nothing was imported", async () => {
    const { container, deps } = setup({
      getPlacesRepo: vi.fn(async () => "example-owner/example-links"),
      previewPlaces: vi.fn(async () => {
        throw {
          code: "invalid_input",
          message:
            "gh is not signed in to GitHub. Pick a links.jsonl file instead.",
        };
      }),
    });
    await settle();
    chooseGithub(container);
    button(container, "Read from GitHub").click();
    await settle();
    await settle();
    expect(container.textContent).toContain("gh is not signed in to GitHub.");
    expect(container.textContent).toContain("Nothing was imported.");
    expect(deps.startPlaces).not.toHaveBeenCalled();
    // The file source still works: Cancel goes back, and the file picker is one click away.
    button(container, "Cancel").click();
    await settle();
    const radio = container.querySelector<HTMLInputElement>(
      'input[type="radio"][value="file"]',
    );
    radio?.click();
    expect(hasButton(container, "Choose a file")).toBe(true);
  });

  it("says why a repo name was not saved and keeps the GitHub source off", async () => {
    const { container, deps } = setup({
      setPlacesRepo: vi.fn(async () => {
        throw {
          code: "invalid_input",
          message: "The repo name must look like owner/name.",
        };
      }),
    });
    await settle();
    chooseGithub(container);
    repoInput(container).value = "nonsense";
    repoInput(container).dispatchEvent(new Event("input"));
    button(container, "Save repo").click();
    await settle();
    expect(container.textContent).toContain("must look like owner/name");
    expect(button(container, "Read from GitHub").disabled).toBe(true);
    expect(deps.previewPlaces).not.toHaveBeenCalled();
  });

  it("a blank repo name turns the GitHub source off again", async () => {
    const { container, deps } = setup({
      getPlacesRepo: vi.fn(async () => "example-owner/example-links"),
      setPlacesRepo: vi.fn(async () => null),
    });
    await settle();
    chooseGithub(container);
    expect(button(container, "Read from GitHub").disabled).toBe(false);
    repoInput(container).value = "";
    repoInput(container).dispatchEvent(new Event("input"));
    button(container, "Save repo").click();
    await settle();
    expect(deps.setPlacesRepo).toHaveBeenCalledWith(null);
    expect(container.textContent).toContain("Off. Save a repo name");
    expect(button(container, "Read from GitHub").disabled).toBe(true);
  });

  it("a links.jsonl file goes through the same file source", async () => {
    const { container, deps } = setup({
      pickImportFile: vi.fn(async () => "/mock/folder/links.jsonl"),
    });
    await settle();
    button(container, "Choose a file").click();
    await settle();
    await settle();
    expect(deps.previewImport).toHaveBeenCalledWith("/mock/folder/links.jsonl");
    expect(deps.previewPlaces).not.toHaveBeenCalled();
  });

  it("a late load of the saved repo does not replace what the owner typed or saved", async () => {
    let load: (repo: string | null) => void = () => {};
    const { container, deps } = setup({
      getPlacesRepo: vi.fn(
        () => new Promise<string | null>((resolve) => (load = resolve)),
      ),
      setPlacesRepo: vi.fn(async (repo: string | null) => repo),
    });
    await settle();
    chooseGithub(container);
    repoInput(container).value = "example-owner/typed-first";
    repoInput(container).dispatchEvent(new Event("input"));
    // The saved name arrives late, after the owner typed.
    load("example-owner/old-saved");
    await settle();
    expect(repoInput(container).value).toBe("example-owner/typed-first");
    expect(container.textContent).toContain("Off. Save a repo name");
    button(container, "Save repo").click();
    await settle();
    expect(deps.setPlacesRepo).toHaveBeenCalledWith(
      "example-owner/typed-first",
    );
    expect(container.textContent).toContain(
      "Reading from example-owner/typed-first.",
    );
  });
});
