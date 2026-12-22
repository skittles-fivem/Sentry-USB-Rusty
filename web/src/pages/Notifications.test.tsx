import assert from 'node:assert/strict'
import test from 'node:test'
import { act, createElement } from 'react'
import { MemoryRouter } from 'react-router-dom'
import { Window } from 'happy-dom'
import Notifications from './Notifications.tsx'

async function mount(run: (container: HTMLElement, win: Window) => Promise<void>) {
  const win = new Window({ url: 'http://localhost/notifications' })
  const descriptors = ['window', 'document', 'navigator', 'IS_REACT_ACT_ENVIRONMENT'].map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries({ window: win, document: win.document, navigator: win.navigator, IS_REACT_ACT_ENVIRONMENT: true })) Object.defineProperty(globalThis, key, { configurable: true, value })
  const { createRoot } = await import('react-dom/client')
  const container = win.document.createElement('div')
  win.document.body.append(container)
  const root = createRoot(container)
  try { await act(async () => root.render(createElement(MemoryRouter, {}, createElement(Notifications)))); await run(container as unknown as HTMLElement, win) }
  finally {
    await act(async () => root.unmount())
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
}
const settings = Object.fromEntries(['archive_start','archive_complete','archive_error','temperature','keep_awake_failure','update','drives','rtc_battery','music_sync','keep_accessory','storage_repair','battery_heat','usb_drive','car_usb','footage_risk','car_unlocked','car_key'].map(key => [key, false]))

test('a failed preference read never presents invented switches; retry preserves unrelated choices', async () => {
  const originalFetch = globalThis.fetch
  let failed = true
  let saved: Record<string, boolean> | undefined
  globalThis.fetch = async (input, init) => {
    if (String(input).includes('/history')) return Response.json({ events: [], total: 0 })
    if (init?.method === 'PUT') { saved = JSON.parse(String(init.body)); return Response.json({}) }
    return failed ? new Response('', { status: 500 }) : Response.json(settings)
  }
  try { await mount(async container => {
    await act(async () => [...container.querySelectorAll('button')].find(button => button.textContent === 'Events')!.click())
    assert.ok(container.querySelector('[role="alert"]'))
    assert.equal(container.querySelectorAll('[role="switch"]').length, 0)
    assert.equal(saved, undefined)
    failed = false
    await act(async () => [...container.querySelectorAll('button')].find(button => button.textContent === 'Retry')!.click())
    const toggle = container.querySelector<HTMLButtonElement>('[aria-label="Archive Started"]')!
    assert.equal(toggle.getAttribute('aria-checked'), 'false')
    await act(async () => toggle.click())
    assert.deepEqual(saved, { ...settings, archive_start: true })
  }) } finally { globalThis.fetch = originalFetch }
})

test('one request per filter change and stale history cannot replace the selected filter', async () => {
  const originalFetch = globalThis.fetch
  let resolveOld: (value: Response) => void = () => {}
  const requests: string[] = []
  globalThis.fetch = async input => {
    const url = String(input)
    if (!url.startsWith('/api/notifications/history')) return Response.json({}, { status: 404 })
    requests.push(url)
    if (url.includes('type=archive_error')) return Response.json({ events: [{ id: 'new', ts: 1, type: 'archive_error', title: 'New', message: 'Filtered result', providers: [] }], total: 1 })
    return new Promise<Response>(resolve => { resolveOld = resolve })
  }
  try { await mount(async (container) => {
    const filter = container.querySelector<HTMLButtonElement>('[role="combobox"][aria-label="Notification type"]')!
    await act(async () => filter.click())
    await act(async () => container.ownerDocument.querySelector<HTMLElement>('[role="option"][data-value="archive_error"]')!.click())
    assert.equal(requests.length, 2)
    await act(async () => resolveOld(Response.json({ events: [{ id: 'old', ts: 1, type: 'archive_start', title: 'Old', message: 'Stale result', providers: [] }], total: 1 })))
    assert.ok(container.textContent!.includes('Filtered result'))
    assert.ok(!container.textContent!.includes('Stale result'))
  }) } finally { globalThis.fetch = originalFetch }
})

test('a filter covers every type of its group, and an event links to the page that fixes it', async () => {
  const originalFetch = globalThis.fetch
  const requests: string[] = []
  globalThis.fetch = async input => {
    requests.push(String(input))
    return Response.json({ total: 2, events: [
      { id: 'a', ts: 1, type: 'gadget_stall', title: 'T', message: 'Stalled', providers: [] },
      { id: 'b', ts: 1, type: 'something_new', title: 'T', message: 'New', providers: [] },
      { id: 'c', ts: 1, type: 'update', title: 'T', message: 'Update available', providers: [] },
    ] })
  }
  try { await mount(async container => {
    assert.ok(container.textContent!.includes('Car USB Connection'), 'named after its group')
    assert.deepEqual([...container.querySelectorAll('a')].map(link => [link.textContent, link.getAttribute('href')]),
      [['See the log', '/logs?tab=archiveloop'], ['Install', '/settings?area=updates']], 'an unknown type has no link')
    await act(async () => container.querySelector<HTMLButtonElement>('[role="combobox"][aria-label="Notification type"]')!.click())
    await act(async () => container.ownerDocument.querySelector<HTMLElement>('[role="option"][data-value="car_usb"]')!.click())
    assert.equal(new URL(requests.at(-1)!, 'http://localhost').searchParams.get('type'), 'drive_absent,gadget_stall')
  }) } finally { globalThis.fetch = originalFetch }
})

test('with no provider and no paired phone the page says alerts reach nobody; what cannot be read says nothing', async () => {
  const originalFetch = globalThis.fetch
  const line = /Alerts are only listed here\. Nothing is sent to your phone yet\./
  let config: () => Response = () => Response.json({})
  let phones: unknown[] = []
  let askedPhones = 0
  globalThis.fetch = async input => {
    const url = String(input)
    if (url.startsWith('/api/setup/config')) return config()
    if (url === '/api/notifications/paired-devices') { askedPhones++; return Response.json({ devices: phones }) }
    if (url.startsWith('/api/notifications/history')) return Response.json({ total: 1, events: [{ id: 'a', ts: 1, type: 'car_unlocked', title: 'T', message: 'M', providers: [] }] })
    return Response.json({})
  }
  const settle = () => act(async () => { await new Promise(resolve => setTimeout(resolve, 20)) })
  try {
    await mount(async (container) => {
      await settle()
      assert.match(container.textContent!, line)
      assert.match(container.textContent!, /No delivery recorded/)
      assert.ok([...container.querySelectorAll('a')].some(a => a.getAttribute('href')?.includes('carlink-log')))
      await act(async () => [...container.querySelectorAll('button')].find(b => b.textContent === 'Set up delivery')!.click())
      assert.doesNotMatch(container.textContent!, line)
    })
    config = () => Response.json({ NTFY_ENABLED: { value: 'true', active: true } })
    await mount(async (container) => { await settle(); assert.doesNotMatch(container.textContent!, line) })
    // A paired phone gets nothing while the app's switch is off, and that needs no question to the outside server.
    config = () => Response.json({}); phones = [{ id: 'p' }]; askedPhones = 0
    await mount(async (container) => { await settle(); assert.match(container.textContent!, line); assert.equal(askedPhones, 0) })
    config = () => Response.json({ MOBILE_PUSH_ENABLED: { value: 'true', active: true } }); phones = []
    await mount(async (container) => { await settle(); assert.match(container.textContent!, line) })
    phones = [{ id: 'p' }]
    await mount(async (container) => { await settle(); assert.doesNotMatch(container.textContent!, line) })
    config = () => Response.json({}, { status: 500 }); phones = []
    await mount(async (container) => { await settle(); assert.doesNotMatch(container.textContent!, line) })
  } finally { globalThis.fetch = originalFetch }
})
