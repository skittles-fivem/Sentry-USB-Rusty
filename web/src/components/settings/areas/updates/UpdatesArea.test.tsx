import assert from 'node:assert/strict'
import test, { mock } from 'node:test'
import { act, createElement, StrictMode } from 'react'
import { Window } from 'happy-dom'
import { MemoryRouter } from 'react-router-dom'
import { resetConfigDraftForTests } from '../../../../lib/settings/configDraft.ts'
import { AreaScopeContext } from '../../rows/rowContext.ts'

// Carried over from the old Software Updates card's test.
test('update installation starts only on explicit action and a failed preflight closes progress while keeping the error visible', async () => {
  const win = new Window({ url: 'http://localhost/settings?area=updates' })
  class TestSocket { static OPEN = 1; readyState = 1; close() {}; send() {}; addEventListener() {}; removeEventListener() {} }
  const values = { window: win, document: win.document, navigator: win.navigator, localStorage: win.localStorage, WebSocket: TestSocket, IS_REACT_ACT_ENVIRONMENT: true }
  const descriptors = Object.keys(values).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const reads: { signal: AbortSignal; resolve: (response: Response) => void }[] = []
  let resolveInternet: (response: Response) => void = () => {}
  const writes: string[] = []
  globalThis.fetch = (input, init) => {
    const url = String(input)
    if (init?.method && init.method !== 'GET') writes.push(url)
    if (url === '/api/system/update-status') return new Promise(resolve => reads.push({ signal: init?.signal as AbortSignal, resolve }))
    if (url === '/api/system/check-internet') return new Promise(resolve => { resolveInternet = resolve })
    if (url === '/api/system/version') return Promise.resolve(Response.json({ version: 'v3.22.7', boot_id: 'boot-before-update' }))
    if (url === '/api/system/check-update') return Promise.resolve(Response.json({ stable: { available: true, version: 'v3.23.0', release_url: '', release_notes: '' } }))
    return Promise.resolve(Response.json({}))
  }
  resetConfigDraftForTests()
  const { createRoot } = await import('react-dom/client')
  const { default: UpdatesArea } = await import('../../../../pages/settings/areas/UpdatesArea.tsx')
  const container = win.document.createElement('div')
  const actions = win.document.createElement('div')
  win.document.body.append(actions, container)
  const root = createRoot(container)
  try {
    await act(async () => root.render(createElement(StrictMode, {},
      createElement(AreaScopeContext.Provider, { value: { area: 'updates', filter: null, actionsSlot: actions as unknown as HTMLElement } }, createElement(UpdatesArea)))))
    assert.equal(reads.length, 2)
    assert.equal(reads[0].signal.aborted, true)
    await act(async () => reads[1].resolve(Response.json({ stable: { available: true, version: 'v3.23.0', release_url: '', release_notes: '' } })))
    await act(async () => reads[0].resolve(Response.json({ stable: { available: true, version: 'v1.0.0', release_url: '', release_notes: '' } })))
    assert.match(container.textContent, /v3.23.0/)
    assert.doesNotMatch(container.textContent, /v1.0.0/)
    assert.deepEqual(writes, [])
    const install = [...container.querySelectorAll('button')].find(item => item.textContent.trim() === 'Install')!
    await act(async () => install.click())
    assert.match(container.textContent, /The Pi restarts, and the car’s drive disconnects/)
    assert.equal(win.document.querySelector('[role="dialog"]'), null, 'the first press only asks')
    await act(async () => [...container.querySelectorAll('button')].find(item => item.textContent.trim() === 'Install and restart')!.click())
    assert.match(win.document.querySelector('[role="dialog"]')!.textContent, /Installing Update/)
    await act(async () => resolveInternet(Response.json({ connected: false })))
    assert.equal(win.document.querySelector('[role="dialog"]'), null)
    assert.match(container.textContent, /No internet connection/)
    assert.deepEqual(writes, [], 'a failed preflight must not POST the update')
    // Checking again after the failure offers the update again.
    const named = (label: string) => [...container.querySelectorAll('button')].find(item => item.textContent.trim() === label)
    assert.equal(named('Install'), undefined)
    await act(async () => actions.querySelector('button')!.click())
    assert.ok(named('Install'), 'the offer is back')
    assert.doesNotMatch(container.textContent, /Update failed/)
  } finally {
    const { wsClient } = await import('../../../../lib/ws.ts')
    wsClient.disconnect()
    await act(async () => root.unmount())
    resetConfigDraftForTests()
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
})

test('a version that automatic updates gave up on can be installed again', async () => {
  const win = new Window({ url: 'http://localhost/settings?area=updates' })
  class TestSocket { static OPEN = 1; readyState = 1; close() {}; send() {}; addEventListener() {}; removeEventListener() {} }
  const values = { window: win, document: win.document, navigator: win.navigator, localStorage: win.localStorage, WebSocket: TestSocket, IS_REACT_ACT_ENVIRONMENT: true }
  const descriptors = Object.keys(values).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  let installAgain = true
  let developer = false
  const installs: unknown[] = []
  globalThis.fetch = async (input, init) => {
    const url = String(input)
    if (url === '/api/system/version') return Response.json({ version: 'v3.23.0', boot_id: 'boot', install_again: installAgain, developer_build: developer })
    if (url === '/api/system/check-internet') return Response.json({ connected: true })
    if (url === '/api/system/update') { installs.push(JSON.parse(String(init?.body))); return Response.json({ error: 'refused' }, { status: 409 }) }
    return Response.json({})
  }
  const { createRoot } = await import('react-dom/client')
  const { default: UpdatesArea } = await import('../../../../pages/settings/areas/UpdatesArea.tsx')
  const settle = () => act(async () => { await new Promise(resolve => setTimeout(resolve, 30)) })
  try {
    for ([installAgain, developer] of [[true, false], [false, false], [true, true]]) {
      resetConfigDraftForTests()
      const container = win.document.createElement('div')
      win.document.body.append(container)
      const root = createRoot(container)
      await act(async () => root.render(createElement(MemoryRouter, {}, createElement(UpdatesArea))))
      await settle()
      const button = [...container.querySelectorAll('button')].find(item => item.textContent.trim() === 'Install again')
      // A developer build came from a file: no release to download again.
      assert.equal(button !== undefined, installAgain && !developer)
      assert.equal(container.textContent.includes('Not finished'), installAgain)
      assert.equal(container.textContent.includes('Install its file again'), developer)
      if (button) {
        await act(async () => button.click())
        await act(async () => [...container.querySelectorAll('button')].find(item => item.textContent.trim() === 'Install and restart')!.click())
        await settle()
      }
      await act(async () => root.unmount())
    }
    assert.deepEqual(installs, [{ version: 'v3.23.0' }])
  } finally {
    const { wsClient } = await import('../../../../lib/ws.ts')
    wsClient.disconnect()
    resetConfigDraftForTests()
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
})

test('a developer build offers the way back to the latest pre-release as well as the official release', async () => {
  const win = new Window({ url: 'http://localhost/settings?area=updates' })
  class TestSocket { static OPEN = 1; readyState = 1; close() {}; send() {}; addEventListener() {}; removeEventListener() {} }
  const values = { window: win, document: win.document, navigator: win.navigator, localStorage: win.localStorage, WebSocket: TestSocket, IS_REACT_ACT_ENVIRONMENT: true }
  const descriptors = Object.keys(values).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  let status: Record<string, unknown> = {}
  let check: Record<string, unknown> = {}
  const writes: string[] = []
  globalThis.fetch = (input, init) => {
    const url = String(input)
    if (init?.method === 'POST') writes.push(url)
    if (url === '/api/system/update-status') return Promise.resolve(Response.json(status))
    if (url === '/api/system/check-update') return Promise.resolve(Response.json(check))
    if (url === '/api/system/version') return Promise.resolve(Response.json({ version: '2026.50.7d', developer_build: true, device_mark: '3878', boot_id: 'boot' }))
    return Promise.resolve(Response.json({}))
  }
  const { createRoot } = await import('react-dom/client')
  const { default: UpdatesArea } = await import('../../../../pages/settings/areas/UpdatesArea.tsx')
  const settle = () => act(async () => { await new Promise(resolve => setTimeout(resolve, 30)) })
  const buttons = (container: HTMLElement) => [...container.querySelectorAll('button')].map(item => item.textContent?.trim())
  const official = { version: 'v2026.49.4', release_url: '', release_notes: '' }
  async function render(reply: Record<string, unknown>) {
    status = reply
    resetConfigDraftForTests()
    const container = win.document.createElement('div') as unknown as HTMLElement
    win.document.body.append(container as never)
    const root = createRoot(container)
    await act(async () => root.render(createElement(MemoryRouter, {}, createElement(UpdatesArea))))
    await settle()
    return { container, root }
  }
  try {
    // The Pi takes pre-releases and the build was made on one: both ways back.
    const both = await render({ revert_stable: official, revert_prerelease: { version: 'v2026.50.2', release_url: '', release_notes: '' } })
    assert.ok(buttons(both.container).includes('Return to pre-release v2026.50.2'))
    assert.ok(buttons(both.container).includes('Return to official release'))
    await act(async () => both.root.unmount())

    // No pre-release to go back to: the official release only, as before.
    const one = await render({ revert_stable: official })
    assert.ok(buttons(one.container).includes('Return to official release'))
    assert.equal(buttons(one.container).some(label => label?.startsWith('Return to pre-release')), false)
    await act(async () => one.root.unmount())

    // An update is under way (another tab started it): it is followed, never started again.
    const running = await render({ running: true, progress: { status: 'installing', message: 'Installing the new files' }, stable: { available: true, ...official } })
    const dialog = () => win.document.querySelector('[role="dialog"]')?.textContent
    assert.match(dialog() ?? '', /Installing the new files/)
    assert.equal(buttons(running.container).includes('Install'), false)
    assert.deepEqual(writes, [])
    await act(async () => running.root.unmount())
    // One that ended is not.
    const over = await render({ running: false, progress: { status: 'installing', message: 'Installing the new files' }, stable: { available: true, ...official } })
    assert.equal(dialog(), undefined)
    assert.ok(buttons(over.container).includes('Install'))
    await act(async () => over.root.unmount())

    // Nothing loaded yet: one press checks and goes on to the question.
    check = { revert_stable: official }
    const none = await render({})
    await act(async () => [...none.container.querySelectorAll('button')].find(item => item.textContent?.trim() === 'Return to official release')!.click())
    await settle()
    assert.match(none.container.textContent!, /Return to v2026\.49\.4\?/)
    await act(async () => none.root.unmount())
  } finally {
    const { wsClient } = await import('../../../../lib/ws.ts')
    wsClient.disconnect()
    resetConfigDraftForTests()
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
})

test('a release install shows why it was refused, and a Pi that did not restart', async () => {
  const NOT_RESTARTED = "The update is installed, but the Pi didn't restart. Restart it to finish the update."
  const win = new Window({ url: 'http://localhost/settings?area=updates' })
  const sockets: { onmessage: ((event: { data: string }) => void) | null }[] = []
  class TestSocket { static OPEN = 1; readyState = 1; onmessage = null; onclose = null; constructor() { sockets.push(this) } close() {} send() {} }
  const values = { window: win, document: win.document, navigator: win.navigator, localStorage: win.localStorage, WebSocket: TestSocket, IS_REACT_ACT_ENVIRONMENT: true }
  const descriptors = Object.keys(values).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  let refuse = true
  const tails: string[] = []
  const line = (message: string) => `2026-12-21T21:27:22-07:00 up=12.3s boot=1a2b3c4d [install] ${message}\n`
  globalThis.fetch = async (input) => {
    const url = String(input)
    if (url.startsWith('/api/logs/update/tail')) {
      tails.push(url)
      const first = !url.includes('cursor=')
      return Response.json({ content: line(first ? 'an older update' : 'Copying the new files'), cursor: 'c1', before: 0, reset: first, has_more: false })
    }
    if (url === '/api/system/update-status') return Response.json({ checked_at: '2026-12-21T10:00:00Z', stable: { available: true, version: 'v3.23.0', release_url: 'https://example.com/r', release_notes: '## Changes\n- **Faster** `archive` <b>now</b>' } })
    if (url === '/api/system/check-internet') return Response.json({ connected: true })
    if (url === '/api/system/version') return Response.json({ version: 'v3.22.7', boot_id: 'boot-before' })
    if (url === '/api/setup/status') return Response.json({ boot_id: 'boot-before' })
    if (url === '/api/system/update') return refuse ? Response.json({ error: NOT_RESTARTED }, { status: 409 }) : Response.json({ status: 'started' })
    return Response.json({})
  }
  const { createRoot } = await import('react-dom/client')
  const { default: UpdatesArea } = await import('../../../../pages/settings/areas/UpdatesArea.tsx')
  const { wsClient } = await import('../../../../lib/ws.ts')
  wsClient.disconnect()
  wsClient.connect()
  const settle = async () => { for (let i = 0; i < 10; i++) await act(async () => { await new Promise((resolve) => setImmediate(resolve)) }) }
  const statusMessage = (data: unknown) => act(async () => { for (const socket of sockets) socket.onmessage?.({ data: JSON.stringify({ type: 'update_status', data }) }) })
  const waiting = () => /Waiting for Pi/.test(win.document.querySelector('[role="dialog"]')?.textContent ?? '')
  mock.timers.enable({ apis: ['setTimeout', 'setInterval'] })
  try {
    for (const round of ['refused', 'told while waiting', 'told after waiting']) {
      refuse = round === 'refused'
      resetConfigDraftForTests()
      const container = win.document.createElement('div')
      win.document.body.append(container)
      const root = createRoot(container)
      await act(async () => root.render(createElement(MemoryRouter, {}, createElement(UpdatesArea))))
      await settle()
      assert.match(container.textContent, /Checked /)
      assert.match(container.textContent, /What’s newChanges•Faster archive <b>now<\/b>Open on GitHub/, 'the notes are text, never HTML')
      await act(async () => [...container.querySelectorAll('button')].find(item => item.textContent.trim() === 'Install')!.click())
      assert.equal(container.querySelectorAll('details summary').length >= 2, true, 'the question shows them too')
      await act(async () => [...container.querySelectorAll('button')].find(item => item.textContent.trim() === 'Install and restart')!.click())
      await settle()
      if (!refuse) {
        const dialog = () => win.document.querySelector('[role="dialog"]')!.textContent
        assert.doesNotMatch(dialog(), /older update/)
        await act(async () => mock.timers.tick(2000))
        await settle()
        assert.match(dialog(), /Live output21:27:22 Copying the new files/)
        await statusMessage({ status: 'restarting' })
        await act(async () => mock.timers.tick(3000))
        await settle()
        assert.ok(waiting(), round)
        assert.match(dialog(), /Restarting for \d+ s/)
        const asked = tails.length
        await act(async () => mock.timers.tick(10000))
        await settle()
        assert.equal(tails.length, asked, 'the log is not asked for while the Pi restarts')
        if (round === 'told after waiting') {
          await act(async () => mock.timers.tick(180000))
          await settle()
          assert.match(container.textContent, /may still be in progress/)
        }
        await statusMessage({ status: 'error', error: NOT_RESTARTED })
        // The waiting is over: nothing replaces the message.
        await act(async () => mock.timers.tick(200000))
        await settle()
      }
      assert.equal(win.document.querySelector('[role="dialog"]'), null, round)
      assert.ok(container.textContent.includes(NOT_RESTARTED), round)
      assert.ok(container.querySelector('a[href="/logs?tab=update"]'), round)
      await act(async () => root.unmount())
    }
  } finally {
    mock.timers.reset()
    wsClient.disconnect()
    resetConfigDraftForTests()
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
})
