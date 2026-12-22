import assert from 'node:assert/strict'
import test from 'node:test'
import { act, createElement } from 'react'
import { Window } from 'happy-dom'

type Event = { status: string; line?: string; error?: string; message?: string; seconds?: number }
let savePreference = async () => Response.json({})

type Card = {
  container: HTMLElement
  emit: (event: Event) => void
  requests: RequestInit[]
}

const CORRUPT = {
  state: 'corrupt', external: true, device: '/dev/fixture', fstype: 'xfs',
  mounted: false, mountpoint: '/backingfiles', cam_disk_present: false,
  dmesg_errors: [], last_repair_log: null,
}

async function withCard(repair: () => Promise<Response>, check: (card: Card) => Promise<void>, saved: unknown = null, persisted = true, health: unknown = CORRUPT) {
  const win = new Window({ url: 'http://localhost/settings' })
  const values = { window: win, document: win.document, navigator: win.navigator, IS_REACT_ACT_ENVIRONMENT: true }
  const descriptors = Object.keys(values).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const { wsClient } = await import('@/lib/ws')
  const { StorageRepairCard } = await import('./StorageRepairCard.tsx')
  const { createRoot } = await import('react-dom/client')
  const oldFetch = globalThis.fetch
  const oldSubscribe = wsClient.subscribe
  const handlers = new Set<(event: unknown) => void>()
  const requests: RequestInit[] = []
  wsClient.subscribe = (_type, handler) => {
    handlers.add(handler)
    return () => { handlers.delete(handler) }
  }
  globalThis.fetch = async (input, init) => {
    const url = String(input)
    if (url === '/api/storage/health') return Response.json(health)
    if (url.startsWith('/api/config/preference?')) return Response.json({ value: false })
    if (url === '/api/config/preference') return savePreference()
    assert.equal(url, '/api/storage/repair')
    if ((init?.method || 'GET') === 'GET') return Response.json({ active: false, record: saved, saved: persisted })
    requests.push(init || {})
    return repair()
  }
  const container = win.document.createElement('div')
  win.document.body.append(container)
  const root = createRoot(container)
  try {
    await act(async () => root.render(createElement(StorageRepairCard)))
    await check({ container: container as unknown as HTMLElement, requests, emit: event => handlers.forEach(handler => handler(event)) })
  } finally {
    await act(async () => root.unmount())
    globalThis.fetch = oldFetch
    wsClient.subscribe = oldSubscribe
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor)
      else Reflect.deleteProperty(globalThis, key)
    }
    win.close()
  }
}

function button(container: HTMLElement, label = 'Repair storage') {
  const result = [...container.querySelectorAll('button')].find(node => node.textContent?.trim() === label)
  assert.ok(result, `missing button: ${label}`)
  return result
}

async function previousLog(card: Card) {
  await act(async () => {
    card.emit({ status: 'running', line: 'Existing repair evidence' })
    card.emit({ status: 'error', error: 'Previous attempt stopped' })
  })
}

for (const status of [409, 500]) test(`rejected repair HTTP ${status} preserves existing and live logs`, async () => {
  let finish!: (response: Response) => void
  const response = new Promise<Response>(resolve => { finish = resolve })
  await withCard(() => response, async card => {
    await previousLog(card)
    await act(async () => button(card.container).click())
    assert.ok(card.container.textContent?.includes('Existing repair evidence'), 'pending request erased the log')
    await act(async () => card.emit({ status: 'running', line: 'Current repair continues' }))
    await act(async () => finish(Response.json({ error: 'Storage repair is already in progress.' }, { status })))
    assert.ok(card.container.textContent?.includes('Existing repair evidence'))
    assert.ok(card.container.textContent?.includes('Current repair continues'))
    assert.ok(card.container.textContent?.includes('already in progress'))
    assert.ok(card.container.textContent?.includes('working'), 'rejection replaced the live repair phase')
  })
})

test('network failure preserves the prior repair log', async () => {
  let fail!: (error: Error) => void
  const response = new Promise<Response>((_resolve, reject) => { fail = reject })
  await withCard(() => response, async card => {
    await previousLog(card)
    await act(async () => button(card.container).click())
    await act(async () => fail(new Error('offline')))
    assert.ok(card.container.textContent?.includes('Existing repair evidence'))
    assert.ok(card.container.textContent?.includes('Could not reach the device'))
  })
})

for (const terminal of ['needs_force', 'reboot_required']) test(`accepted repair keeps early progress and ${terminal} received before HTTP completion`, async () => {
  let finish!: (response: Response) => void
  const response = new Promise<Response>(resolve => { finish = resolve })
  await withCard(() => response, async card => {
    await previousLog(card)
    await act(async () => button(card.container).click())
    assert.ok(card.container.textContent?.includes('Existing repair evidence'), 'old log cleared before acceptance')
    await act(async () => {
      card.emit({ status: 'running', line: 'New repair first line' })
      card.emit({ status: terminal, message: 'Early terminal result' })
    })
    await act(async () => finish(Response.json({ status: 'started' })))
    assert.ok(!card.container.textContent?.includes('Existing repair evidence'))
    assert.ok(!card.container.textContent?.includes('Previous attempt stopped'))
    assert.ok(card.container.textContent?.includes('New repair first line'))
    assert.ok(card.container.textContent?.includes('Early terminal result'))
    assert.ok(!card.container.textContent?.includes('working'), 'acceptance overwrote a terminal event')
    assert.deepEqual(JSON.parse(String(card.requests[0].body)), { confirm_destructive: false })
  })
})

test('two immediate clicks submit only one repair request', async () => {
  let finish!: (response: Response) => void
  const response = new Promise<Response>(resolve => { finish = resolve })
  await withCard(() => response, async card => {
    const start = button(card.container)
    await act(async () => { start.click(); start.click() })
    assert.equal(card.requests.length, 1)
    await act(async () => finish(Response.json({ status: 'started' })))
  })
})

test('rejected force request preserves the log and confirmation context', async () => {
  await withCard(async () => Response.json({ error: 'Already in progress' }, { status: 409 }), async card => {
    await act(async () => {
      card.emit({ status: 'running', line: 'Evidence before force confirmation' })
      card.emit({ status: 'needs_force', message: 'Force repair may lose recent metadata.' })
    })
    await act(async () => button(card.container, 'Force repair (destroys XFS log)').click())
    assert.deepEqual(JSON.parse(String(card.requests[0].body)), { confirm_destructive: true })
    assert.ok(card.container.textContent?.includes('Evidence before force confirmation'))
    assert.ok(card.container.textContent?.includes('Force repair may lose recent metadata.'))
    assert.ok(card.container.textContent?.includes('Already in progress'))
  })
})

test('a saved "destructive step needed" survives a page refresh', async () => {
  const saved = { phase: 'needs_force', device: '/dev/fixture', message: 'Saved: the safe repair could not fix it.', log_file: null }
  await withCard(async () => Response.json({ status: 'started' }), async card => {
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 0)) })
    assert.ok(card.container.textContent?.includes('Saved: the safe repair could not fix it.'))
    assert.ok(button(card.container, 'Force repair (destroys XFS log)'))
    assert.equal(card.requests.length, 0)
  }, saved)
})

test('an interrupted repair is shown as a failure, not as idle', async () => {
  const saved = { phase: 'interrupted', device: '/dev/fixture', message: 'The repair stopped before it finished.', log_file: null }
  await withCard(async () => Response.json({ status: 'started' }), async card => {
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 0)) })
    assert.ok(card.container.textContent?.includes('The repair stopped before it finished.'))
    assert.ok(button(card.container))
  }, saved)
})

test('a successful repair counts down to the automatic reboot', async () => {
  await withCard(async () => Response.json({ status: 'started' }), async card => {
    await act(async () => card.emit({ status: 'rebooting', seconds: 15, message: 'Repair complete and the disk images check out.' } as Event))
    assert.ok(card.container.textContent?.includes('Repair complete and the disk images check out.'))
    assert.ok(card.container.textContent?.includes('Rebooting in 15 s'))
    assert.ok(!card.container.textContent?.includes('Repair storage'), 'repair button offered during reboot')
  })
})

test('an outcome the Pi could not save says so', async () => {
  const saved = { phase: 'failed', device: '/dev/fixture', message: 'Repair failed.', log_file: null }
  await withCard(async () => Response.json({ status: 'started' }), async card => {
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 0)) })
    assert.ok(card.container.textContent?.includes('Repair failed.'))
    assert.ok(card.container.textContent?.includes("won't be shown again after a restart"))
  }, saved, false)
})

test('a footage drive XFS shut down shows as shut down, not healthy, and offers no repair yet', async () => {
  await withCard(async () => Response.json({}), async card => {
    const text = card.container.textContent ?? ''
    assert.ok(text.includes('Shut down'), text)
    assert.ok(text.includes('Reboot the Pi'), text)
    assert.ok(!text.includes('no repair needed'), text)
    assert.ok(![...card.container.querySelectorAll('button')].some(b => b.textContent?.trim() === 'Repair storage'))
  }, null, true, {
    ...CORRUPT, state: 'shut_down', mounted: true, cam_disk_present: true,
    monitor: { state: 'failed', since_unix: 1, device: 'mmcblk0p3', reason: 'XFS shut it down', first_line: 'XFS (mmcblk0p3): Metadata CRC error', last_line: null, events: 4 },
  })
})

test('a drive that reported errors but still works says so instead of "healthy"', async () => {
  await withCard(async () => Response.json({}), async card => {
    const text = card.container.textContent ?? ''
    assert.ok(text.includes('reported errors'), text)
    assert.ok(text.includes('XFS (mmcblk0p3): Metadata CRC error'), text)
    assert.ok(!text.includes('no repair needed'), text)
  }, null, true, {
    ...CORRUPT, state: 'healthy', mounted: true, cam_disk_present: true,
    monitor: { state: 'warning', since_unix: 1, device: 'mmcblk0p3', reason: 'XFS reported damage', first_line: 'XFS (mmcblk0p3): Metadata CRC error', last_line: null, events: 1 },
  })
})

test('an auto repair switch that could not be saved goes back and says so', async () => {
  await withCard(async () => Response.json({}), async card => {
    const toggle = () => card.container.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')[0]
    savePreference = async () => Response.json({ error: 'The drive is read-only' }, { status: 500 })
    await act(async () => toggle().click())
    assert.equal(toggle().checked, false)
    assert.match(card.container.querySelector('[role="alert"]')?.textContent ?? '', /The drive is read-only/)
    savePreference = async () => Response.json({})
    await act(async () => toggle().click())
    assert.equal(toggle().checked, true)
    assert.equal(card.container.querySelector('[role="alert"]'), null)
  })
})
