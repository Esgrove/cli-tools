import { afterEach, beforeEach, describe, expect, test } from "bun:test";

import { confirmTrashModal, promptMoveModal } from "../src/modal";

type Listener = (event: Event) => void;

/** The parts of a DOM element that the dialog uses. */
class FakeElement {
  textContent = "";
  innerHTML = "";
  readonly classes = new Set<string>();
  readonly classList = {
    add: (name: string): void => {
      this.classes.add(name);
    },
    remove: (name: string): void => {
      this.classes.delete(name);
    },
    toggle: (name: string, force: boolean): void => {
      if (force) {
        this.classes.add(name);
      } else {
        this.classes.delete(name);
      }
    },
  };
  private readonly listeners = new Map<string, Set<Listener>>();

  constructor(
    private readonly page: FakePage,
    private readonly textInput: FakeElement | null = null,
  ) {}

  focus(): void {
    this.page.activeElement = this;
  }

  querySelector(): FakeElement | null {
    return this.innerHTML.includes('type="text"') ? this.textInput : null;
  }

  addEventListener(type: string, listener: Listener): void {
    const listeners = this.listeners.get(type) ?? new Set<Listener>();
    listeners.add(listener);
    this.listeners.set(type, listeners);
  }

  removeEventListener(type: string, listener: Listener): void {
    this.listeners.get(type)?.delete(listener);
  }

  dispatch(type: string, fields: object = {}): boolean {
    let isPrevented = false;
    const event = {
      ...fields,
      target: this,
      preventDefault: (): void => {
        isPrevented = true;
      },
    } as unknown as Event;
    for (const listener of [...(this.listeners.get(type) ?? [])]) {
      listener(event);
    }
    return !isPrevented;
  }
}

/** A page with the elements of the dialog and a row button behind it. */
class FakePage extends Map<string, FakeElement> {
  activeElement: FakeElement;
  readonly rowButton: FakeElement;
  readonly textInput: FakeElement;
  readonly root: FakeElement;

  constructor() {
    super();
    this.root = new FakeElement(this);
    this.rowButton = new FakeElement(this);
    this.textInput = new FakeElement(this);
    this.activeElement = this.rowButton;
    for (const id of ["action-modal-backdrop", "action-modal-form", "modal-title", "modal-confirm", "modal-cancel"]) {
      this.set(id, new FakeElement(this));
    }
    this.set("modal-body", new FakeElement(this, this.textInput));
  }

  element(id: string): FakeElement {
    const element = this.get(id);
    if (!element) {
      throw new Error(`no element ${id}`);
    }
    return element;
  }

  /** Press Enter on the focused element, which submits the form for a submit button. */
  pressEnter(repeat = false): void {
    const form = this.element("action-modal-form");
    if (this.activeElement === this.element("modal-confirm") && form.dispatch("keydown", { key: "Enter", repeat })) {
      form.dispatch("submit");
    }
  }
}

const originalDocument = globalThis.document;
let page: FakePage;

beforeEach(() => {
  page = new FakePage();
  globalThis.document = {
    getElementById: (id: string) => page.get(id) ?? null,
    addEventListener: (type: string, listener: Listener) => page.root.addEventListener(type, listener),
    removeEventListener: (type: string, listener: Listener) => page.root.removeEventListener(type, listener),
  } as unknown as Document;
});

afterEach(() => {
  globalThis.document = originalDocument;
});

describe("confirmation dialogs", () => {
  test("the trash dialog focuses its confirm button and Enter confirms it once", async () => {
    const confirmed = confirmTrashModal(["D:\\a.txt"]);
    expect(page.activeElement).toBe(page.element("modal-confirm"));

    page.pressEnter();

    expect(await confirmed).toBe(true);
    expect(page.element("action-modal-backdrop").classes.has("hidden")).toBe(true);
  });

  test("a second dialog does nothing while one is open", async () => {
    const first = confirmTrashModal(["first.txt"]);
    const title = page.element("modal-body").innerHTML;

    expect(await confirmTrashModal(["second.txt"])).toBe(false);
    expect(await promptMoveModal(["third.txt"])).toBeNull();
    expect(page.element("modal-body").innerHTML).toBe(title);

    page.pressEnter();
    expect(await first).toBe(true);

    const next = confirmTrashModal(["next.txt"]);
    page.root.dispatch("keydown", { key: "Escape" });
    expect(await next).toBe(false);
  });

  test("holding the Enter that opened the dialog does not confirm it", async () => {
    const confirmed = confirmTrashModal(["a.txt"]);

    page.pressEnter(true);
    page.element("modal-cancel").dispatch("click");

    expect(await confirmed).toBe(false);
  });

  test("the move dialog focuses its text input", async () => {
    const result = promptMoveModal(["a.txt"]);

    expect(page.activeElement).toBe(page.textInput);

    page.element("modal-cancel").dispatch("click");
    expect(await result).toBeNull();
  });
});
