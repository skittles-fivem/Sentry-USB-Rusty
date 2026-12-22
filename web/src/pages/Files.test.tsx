import assert from "node:assert/strict"
import test from "node:test"
import { act, createElement } from "react"
import { Window } from "happy-dom"
import MultiFileUploader from "../components/upload/MultiFileUploader.tsx"
import { reloadHeld } from "../lib/holdReload.ts"
import Files from "./Files.tsx"

async function mount(run: (container: HTMLElement, win: Window) => Promise<void>, page = createElement(Files)) {
  const win = new Window({ url: "http://localhost/files" })
  const values = {
    window: win,
    document: win.document,
    navigator: win.navigator,
    IS_REACT_ACT_ENVIRONMENT: true,
    confirm: () => true,
  }
  const previous = Object.keys(values).map(
    (key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const,
  )
  for (const [key, value] of Object.entries(values))
    Object.defineProperty(globalThis, key, { configurable: true, value })
  const { createRoot } = await import("react-dom/client")
  const container = win.document.createElement("div")
  win.document.body.append(container)
  const root = createRoot(container)
  try {
    await act(async () => root.render(page))
    await act(async () => new Promise((resolve) => setTimeout(resolve, 20)))
    await run(container as unknown as HTMLElement, win)
  } finally {
    await act(async () => root.unmount())
    for (const [key, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor)
      else Reflect.deleteProperty(globalThis, key)
    }
    win.close()
  }
}
const entry = (name: string, path: string, is_dir = false) => ({
  name,
  path,
  is_dir,
  size: 100,
  mod_time: "2026-09-27T12:00:00Z",
})

test("Files starts at TeslaCam and ignores a late response after location changes", async () => {
  const previous = globalThis.fetch
  let oldResolve: ((response: Response) => void) | undefined
  globalThis.fetch = async (input) => {
    const url = String(input)
    if (url === "/api/config") return Response.json({ has_cam: "yes" })
    const path = new URL(url, "http://localhost").searchParams.get("path")
    if (path === "/mutable/TeslaCam/older")
      return new Promise((resolve) => {
        oldResolve = resolve
      })
    return Response.json({
      entries:
        path === "/mutable/TeslaCam"
          ? [entry("older", "/mutable/TeslaCam/older", true)]
          : [entry("current.wav", "/mutable/LockChime/current.wav")],
    })
  }
  try {
    await mount(async (container) => {
      const location = container.querySelector<HTMLButtonElement>('[aria-label="File location"]')!
      assert.ok(location.textContent?.includes("TeslaCam"))
      await act(async () =>
        [...container.querySelectorAll("button")].find((b) => b.textContent === "older")!.click(),
      )
      await act(async () => new Promise((resolve) => setTimeout(resolve, 20)))
      assert.ok(oldResolve)
      await act(async () => location.click())
      await act(async () => container.ownerDocument.querySelector<HTMLElement>('[role="option"][data-value="Lock Sounds"]')!.click())
      await act(async () => new Promise((resolve) => setTimeout(resolve, 20)))
      await act(async () =>
        oldResolve!(
          Response.json({ entries: [entry("stale.mp4", "/mutable/TeslaCam/older/stale.mp4")] }),
        ),
      )
      assert.ok(container.textContent!.includes("current.wav"))
      assert.ok(!container.textContent!.includes("stale.mp4"))
    })
  } finally {
    globalThis.fetch = previous
  }
})

test("Music says that a music share's sync deletes what is added here", async () => {
  const previous = globalThis.fetch
  try {
    for (const synced of ["yes", "no"]) {
      globalThis.fetch = async (input) =>
        String(input) === "/api/config" ? Response.json({ has_music: "yes", music_synced: synced }) : Response.json({ entries: [] })
      await mount(async (container) => {
        assert.ok(!container.textContent!.includes("music share"), "only on Music")
        await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="File location"]')!.click())
        await act(async () => container.ownerDocument.querySelector<HTMLElement>('[role="option"][data-value="Music"]')!.click())
        await act(async () => new Promise((resolve) => setTimeout(resolve, 20)))
        assert.equal(container.textContent!.includes("deleted at the next music sync"), synced === "yes")
      })
    }
  } finally {
    globalThis.fetch = previous
  }
})

test("failed deletion keeps the item selected and explains the failure", async () => {
  const previous = globalThis.fetch
  globalThis.fetch = async (input, init) => {
    if (String(input) === "/api/config") return Response.json({ has_cam: "yes" })
    if (init?.method === "DELETE")
      return Response.json({ error: "Read-only filesystem" }, { status: 403 })
    return Response.json({ entries: [entry("keep.wav", "/mutable/LockChime/keep.wav")] })
  }
  try {
    await mount(async (container, win) => {
      const selected = container.querySelector<HTMLInputElement>('[aria-label="Select keep.wav"]')!
      await act(async () => selected.click())
      await act(async () =>
        [...container.querySelectorAll("button")].find((b) => b.textContent === "Delete")!.click(),
      )
      // The in-app confirm dialog is portalled into <body>.
      const confirmButton = [...win.document.body.querySelectorAll("button")].find(
        (b) => b.textContent === "Delete permanently",
      )
      assert.ok(confirmButton, "delete asks for confirmation in an app dialog")
      await act(async () => (confirmButton as unknown as HTMLButtonElement).click())
      await act(async () => new Promise((resolve) => setTimeout(resolve, 20)))
      assert.ok(
        container.querySelector('[role="alert"]')?.textContent?.includes("Read-only filesystem"),
      )
      assert.equal(
        container.querySelector<HTMLInputElement>('[aria-label="Select keep.wav"]')!.checked,
        true,
      )
    })
  } finally {
    globalThis.fetch = previous
  }
})

for (const storage of ["available", "unavailable", "folder-present"] as const) {
  test(`missing Wraps is empty only when its parent confirms absence: ${storage}`, async () => {
    const previous = globalThis.fetch
    const requests: string[] = []
    globalThis.fetch = async (input, init) => {
      assert.ok(!init?.method || init.method === "GET")
      if (String(input) === "/api/config") return Response.json({ has_cam: "yes" })
      const path = new URL(String(input), "http://localhost").searchParams.get("path")!
      requests.push(path)
      if (path === "/mutable/Wraps" || (path === "/mutable" && storage === "unavailable"))
        return Response.json({ error: "Folder unavailable. Check that its drive is mounted." }, { status: 404 })
      return Response.json({ entries: path === "/mutable" && storage === "folder-present" ? [entry("Wraps", "/mutable/Wraps", true)] : [] })
    }
    try {
      await mount(async container => {
        const location = container.querySelector<HTMLButtonElement>('[aria-label="File location"]')!
        if (!location.textContent?.includes("Wraps")) {
          await act(async () => location.click())
          await act(async () => container.ownerDocument.querySelector<HTMLElement>('[role="option"][data-value="Wraps"]')!.click())
          await act(async () => new Promise(resolve => setTimeout(resolve, 20)))
        }
        assert.ok(requests.includes("/mutable"))
        assert.equal(!!container.querySelector('[role="alert"]'), storage !== "available")
        assert.equal(container.textContent!.includes("No wraps yet."), storage === "available")
      })
    } finally {
      globalThis.fetch = previous
    }
  })
}

test("missing Wraps subfolders retain the folder error", async () => {
  const previous = globalThis.fetch
  const requests: string[] = []
  globalThis.fetch = async input => {
    if (String(input) === "/api/config") return Response.json({ has_cam: "yes" })
    const path = new URL(String(input), "http://localhost").searchParams.get("path")!
    requests.push(path)
    if (path === "/mutable/Wraps/gone")
      return Response.json({ error: "Folder unavailable. Check that its drive is mounted." }, { status: 404 })
    return Response.json({ entries: [entry("gone", "/mutable/Wraps/gone", true)] })
  }
  try {
    await mount(async container => {
      await act(async () => [...container.querySelectorAll("button")].find(button => button.textContent === "gone")!.click())
      await act(async () => new Promise(resolve => setTimeout(resolve, 20)))
      assert.ok(container.querySelector('[role="alert"]')?.textContent?.includes("Folder unavailable"))
      assert.ok(!requests.includes("/mutable"))
    })
  } finally {
    globalThis.fetch = previous
  }
})

/** Drops a file on `target`, as from another window: no input or change event comes with it. */
async function drop(target: Element, win: Window) {
  const event = new win.Event("drop", { bubbles: true, cancelable: true })
  Object.defineProperty(event, "dataTransfer", { value: { items: [], files: [new File(["x"], "a.wav")] } })
  await act(async () => {
    target.dispatchEvent(event as unknown as Event)
    await new Promise((resolve) => setTimeout(resolve, 20))
  })
}

test("dropped files that still need a retry hold back the reload of an updated page", async () => {
  const previous = { fetch: globalThis.fetch, xhr: globalThis.XMLHttpRequest }
  globalThis.fetch = async (input) =>
    Response.json(String(input) === "/api/config" ? { has_cam: "yes" } : { entries: [] })
  // The Pi restarts during the upload.
  globalThis.XMLHttpRequest = class {
    upload = {}
    onerror: (() => void) | null = null
    open() {}
    send() { this.onerror?.() }
  } as unknown as typeof XMLHttpRequest
  try {
    await mount(async (container, win) => {
      assert.equal(reloadHeld(), false)
      await drop(container.querySelector(".glass-card > nav")!, win)
      assert.match(container.textContent!, /Connection lost/)
      assert.equal(reloadHeld(), true)
      await act(async () => container.querySelector<HTMLElement>('[aria-label="Dismiss upload results"]')!.click())
      assert.equal(reloadHeld(), false)
    })
  } finally {
    globalThis.fetch = previous.fetch
    globalThis.XMLHttpRequest = previous.xhr
  }
})

test("files waiting to be shared hold back the reload until they are sent", async () => {
  const button = (container: HTMLElement) =>
    [...container.querySelectorAll("button")].find((b) => b.textContent === "Upload")!
  await mount(async (container, win) => {
    assert.equal(reloadHeld(), false)
    await drop(container.querySelector(".border-dashed")!, win)
    assert.equal(reloadHeld(), true)
    await act(async () => button(container).click())
    assert.match(container.textContent!, /Uploaded successfully|uploaded!/)
    assert.equal(reloadHeld(), false)
  }, createElement(MultiFileUploader, {
    accept: "audio/*", maxFiles: 5, rateLimitText: "", accentColor: "violet",
    validateFile: async () => ({ ok: true }), renderPreview: () => null, renderFields: () => null,
    isEntryReady: () => true, onUpload: async () => ({ success: true, message: "" }),
  }))
})

test("Music can't be changed while the car has the drive; disconnecting asks first", async () => {
  const previous = globalThis.fetch
  let connected = true
  const posts: string[] = []
  globalThis.fetch = async (input, init) => {
    const url = String(input)
    if (url === "/api/config") return Response.json({ has_music: "yes" })
    if (url === "/api/status") return Response.json({ drives_active: connected ? "yes" : "no" })
    if (init?.method) {
      posts.push(url)
      connected = JSON.parse(String(init.body)).connected
      return Response.json({})
    }
    return Response.json({ entries: [] })
  }
  const settle = () => act(async () => new Promise((resolve) => setTimeout(resolve, 20)))
  try {
    await mount(async (container, win) => {
      const press = async (label: string) => {
        const found = [...win.document.body.querySelectorAll("button")].filter((b) => b.textContent === label).at(-1)
        assert.ok(found, label)
        await act(async () => (found as unknown as HTMLButtonElement).click())
        await settle()
      }
      const go = async (tab: string) => {
        await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="File location"]')!.click())
        await act(async () => container.ownerDocument.querySelector<HTMLElement>(`[role="option"][data-value="${tab}"]`)!.click())
        await settle()
      }
      await go("Music")
      assert.match(container.textContent!, /The car is using this drive\. To add or delete files, disconnect it from the car/)
      await press("New folder")
      assert.match(container.querySelector('[role="alert"]')!.textContent!, /Disconnect it from the car first/)
      assert.deepEqual(posts, [])
      await press("Disconnect from car")
      assert.deepEqual(posts, [], "asked first")
      await press("Disconnect from car")
      assert.deepEqual(posts, ["/api/system/toggle-drives"])
      // The way back stays on every tab.
      await go("Wraps")
      assert.match(container.textContent!, /the car isn't recording/)
      assert.match(container.textContent!, /saved on the Pi\. The car gets them when its drive next reconnects/)
      await press("Connect to car")
      assert.equal(connected, true)
      assert.doesNotMatch(container.textContent!, /isn't recording/)
    })
  } finally {
    globalThis.fetch = previous
  }
})

test("removing clips says that the footage stays in its snapshots", async () => {
  const previous = globalThis.fetch
  globalThis.fetch = async (input) => String(input) === "/api/config"
    ? Response.json({ has_cam: "yes" })
    : Response.json({ entries: [entry("clip", "/mutable/TeslaCam/SavedClips/clip")] })
  try {
    await mount(async (container, win) => {
      const location = container.querySelector<HTMLButtonElement>('[aria-label="File location"]')!
      if (!location.textContent?.includes("TeslaCam")) {
        await act(async () => location.click())
        await act(async () => container.ownerDocument.querySelector<HTMLElement>('[role="option"][data-value="TeslaCam"]')!.click())
        await act(async () => new Promise((resolve) => setTimeout(resolve, 20)))
      }
      await act(async () => container.querySelector<HTMLInputElement>('[aria-label="Select clip"]')!.click())
      await act(async () => [...container.querySelectorAll("button")].find((b) => b.textContent === "Delete")!.click())
      assert.match(win.document.body.textContent!, /The footage stays in its snapshots/)
      assert.doesNotMatch(win.document.body.textContent!, /deleted permanently/)
    })
  } finally {
    globalThis.fetch = previous
  }
})

test("a tap on a file opens it, and one selected file downloads as itself", async () => {
  const previous = globalThis.fetch
  const file = "/mutable/TeslaCam/SavedClips/clip/2026-09-27_12-00-00-front.mp4"
  globalThis.fetch = async (input) => String(input) === "/api/config"
    ? Response.json({ has_cam: "yes" })
    : Response.json({ entries: [entry("2026-09-27_12-00-00-front.mp4", file, false), entry("old", "/mutable/TeslaCam/SavedClips/old", true)] })
  try {
    await mount(async (container, win) => {
      const links: string[] = []
      win.document.addEventListener("click", (event) => {
        const link = (event.target as unknown as HTMLElement).closest("a")
        if (link) { event.preventDefault(); links.push(link.getAttribute("href")!) }
      })
      assert.equal(win.document.querySelector("video"), null, "nothing loads before the sheet opens")
      await act(async () => [...container.querySelectorAll("button")].find((b) => b.textContent === "2026-09-27_12-00-00-front.mp4")!.click())
      const sheet = win.document.querySelector('[role="dialog"]') as unknown as HTMLElement
      assert.equal(sheet.querySelector("video")!.getAttribute("src"), "/TeslaCam/SavedClips/clip/2026-09-27_12-00-00-front.mp4")
      assert.match(sheet.textContent!, /100 B/)
      assert.equal(container.querySelector<HTMLInputElement>('[aria-label="Select 2026-09-27_12-00-00-front.mp4"]')!.checked, false)
      await act(async () => [...sheet.querySelectorAll("button")].find((b) => b.textContent === "Download")!.click())
      await act(async () => sheet.querySelector<HTMLElement>('[aria-label="Close"]')!.click())
      await act(async () => container.querySelector<HTMLInputElement>('[aria-label="Select 2026-09-27_12-00-00-front.mp4"]')!.click())
      await act(async () => [...container.querySelectorAll("button")].find((b) => b.textContent === "Download")!.click())
      assert.deepEqual(links, [`/api/files/download?path=${encodeURIComponent(file)}`, `/api/files/download?path=${encodeURIComponent(file)}`])
    })
  } finally {
    globalThis.fetch = previous
  }
})
