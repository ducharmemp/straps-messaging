local root = vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p:h:h:h')
vim.opt.rtp:prepend(root)
vim.opt.rtp:prepend(vim.env.STRAPS_ROOT or (root .. '/../straps'))
local registry = require('straps.registry')
local state = require('straps.state')
local loop = require('straps.loop')
local steering = require('straps.steering')
local provenance = require('straps.provenance')
local messenger = require('straps_messenger')
local dir = vim.fn.tempname()
local sessions_dir = dir .. '/sessions'
local helper_state = dir .. '/state'
vim.fn.mkdir(helper_state, 'p')
require('straps').config.session_dir = sessions_dir
require('straps.provider').register()
registry.define({ name = 'hook.confirm', kind = 'hook', source = 'return function() return true end' })
registry.define({ name = 'fn.provider', kind = 'fn', source = 'return function(req, ctx) return _G.inbound_provider(req, ctx) end' })
local release
local provider_requests = 0
_G.inbound_provider = function(_, ctx)
  provider_requests = provider_requests + 1
  if _G.inbound_hold then ctx.await(function(resolve) release = resolve end) end
  return { stop_reason = 'end_turn', content = { { type = 'text', text = 'done' } } }
end
local count = 0
local function check(value, message)
  count = count + 1
  if count == tonumber(vim.env.MESSENGER_INVERT) then value = not value end
  assert(value, 'assertion ' .. count .. ': ' .. message)
end
local helper = '/test/helper'
local notes = {}
vim.notify = function(text) notes[#notes + 1] = text end
local calls = {}
local real_system = vim.system
vim.system = function(argv, opts, cb)
  if not vim.startswith(argv[1], helper) then return real_system(argv, opts, cb) end
  local p = { argv = argv, opts = opts or {}, exit = cb, command = argv[4], started = vim.uv.hrtime() }
  function p.write(_, data) p.closed = data == nil end
  function p.kill()
    if p.done then return end
    p.killed, p.done = true, true
    if p.exit then p.exit({ code = 0, signal = 9 }) end
  end
  function p.wait(_, timeout)
    p.waited = { calls = #calls, timeout = timeout }
    p.done = true
    return { code = 0, signal = 0 }
  end
  calls[#calls + 1] = p
  return p
end
messenger._timing.retry_ms, messenger._timing.backoff_ms, messenger._timing.fast_ms = 10, 40, -1
messenger._timing.unpaired_ms, messenger._timing.poll_ms, messenger._timing.refresh_ms = 30, 30, 0
local function wait_for(fn, what)
  assert(vim.wait(3000, fn, 2), 'timed out waiting for ' .. what)
end
local function open(command)
  for _, p in ipairs(calls) do
    if not p.done and p.command == command then return p end
  end
end
local function next_call(command)
  wait_for(function() return open(command) ~= nil end, command)
  return open(command)
end
local function finish(p, output, code)
  p.done = true
  if code == nil or code == 0 then p.opts.stdout(nil, output) else p.opts.stderr(nil, output) end
  p.exit({ code = code or 0, signal = 0 })
end
local function input(p) return vim.json.decode(p.opts.stdin) end
local function follows(p, q)
  for i, call in ipairs(calls) do
    if call == p then return calls[i + 1] == q end
  end
  return false
end
local function sync_output(fields)
  return vim.json.encode(vim.tbl_extend('force', {
    status = 'ok', slots = 'unchanged', pending = 0, cut = {}, deliver = {}, undeliverable = {}, stale_seq = 0, pruned_new = 0,
    dropped = 0, reservations_left = 1048576, section_errors = {}, more = false,
  }, fields or {}))
end
local function count_of(command)
  local n = 0
  for _, p in ipairs(calls) do if p.command == command then n = n + 1 end end
  return n
end
local function noted(text)
  local n = 0
  for _, note in ipairs(notes) do if note:find(text, 1, true) then n = n + 1 end end
  return n
end
local function settle()
  local done = false
  vim.schedule(function() done = true end)
  wait_for(function() return done end, 'scheduled work')
end
local function active_timers()
  local n = 0
  vim.uv.walk(function(h) if h:get_type() == 'timer' and h:is_active() then n = n + 1 end end)
  return n
end
local function pair() vim.fn.writefile({ '{}' }, helper_state .. '/state.json') end
local function unpair() vim.fn.delete(helper_state .. '/state.json') end
local function setup(opts)
  messenger.setup(vim.tbl_extend('force', { helper = helper, state = helper_state, inbound_sessions = true }, opts or {}))
end
local function close_all()
  for _, p in ipairs(calls) do p.done = true end
end
local function cycle(output)
  local p = next_call('sync')
  finish(p, output or sync_output())
  return p
end
local function to_sync()
  settle()
  local wait
  wait_for(function()
    local p = open('sync')
    if p then
      finish(p, sync_output())
      return false
    end
    wait = open('wait')
    return wait ~= nil
  end, 'a wait with no sync in flight')
  finish(wait, vim.json.encode({ status = 'empty' }))
  return next_call('sync')
end
local function listed(p, buf)
  for _, item in ipairs(input(p).sessions) do
    if item.thread == vim.b[buf].straps_messenger_thread_id then return item end
  end
end
local function session(title)
  local buf = state.new_session()
  if title then assert(state.set_session_title(vim.api.nvim_buf_get_name(buf), title)) end
  return buf
end
local function record(n, thread, text, reply)
  return { type = thread and 'session.send' or 'note.reply', id = ('%032x'):format(n), thread = thread, at = 1767139200000 + n,
    body = { text = text or ('phone ' .. n), reply = reply or (not thread and ('%032x'):format(n + 4096) or nil) } }
end
local function phone_answer(n, thread, body)
  return { type = 'session.answer', id = ('%032x'):format(n), thread = thread, at = 1767139200000 + n, body = body }
end
local function user(pattern, data) vim.api.nvim_exec_autocmds('User', { pattern = pattern, data = data }) end
local function nest(levels)
  local body = {}
  local inner = body
  for _ = 2, levels do
    inner.a = {}
    inner = inner.a
  end
  inner.n = 1
  return body
end
local function inbound_autocmds(event)
  return #vim.api.nvim_get_autocmds({ group = 'straps_messenger.inbound', event = event })
end

local function check_removed_tools()
  for _, name in ipairs({ 'ask_app', 'message_app', 'messenger_draft' }) do
    check(registry.get('tool.' .. name) == nil, 'setup leaves tool.' .. name .. ' unregistered')
  end
  check(messenger.agent_draft == nil and messenger.ask_app == nil and messenger.message_app == nil, 'no Lua agent messaging exports')
end
messenger.setup()
check_removed_tools()
for _ = 1, 2 do
  setup({ agent_drafts = true, agent_messages = true })
  check_removed_tools()
end
check(not pcall(setup, { inbound_sessions = 'yes' }) and select(2, pcall(setup, { inbound_sessions = 'yes' })):find('inbound_sessions must be boolean', 1, true),
  'non-boolean inbound_sessions refused')

setup()
vim.wait(100, function() return false end, 5)
check(#calls == 0, 'unpaired state runs no helper')
check(messenger.status() == 'unpaired', 'status unpaired before state.json exists')
pair()
local inbox = next_call('inbox')
check(messenger.status() == 'running', 'timer activates once state.json exists')
check(inbound_autocmds('VimLeavePre') == 1, 'activation creates one inbound VimLeavePre autocmd')
local a = session('Alpha task')
local child = session('Child task')
vim.b[child].straps_parent = a
local peer = state.new_session()
local untitled_name = vim.fs.basename(vim.api.nvim_buf_get_name(peer))
finish(inbox, '[]')
local first = next_call('sync')
check(count_of('wait') == 0, 'the first sync follows the first inbox before any wait')
local body = input(first)
check(body.instance == vim.g.straps_messenger_instance and body.pid == vim.fn.getpid() and vim.islist(body.waiting) and #body.waiting == 0,
  'sync input carries the instance, the pid and an empty waiting list')
check(listed(first, a) and listed(first, a).title == 'Alpha task', 'a top-level session is listed with its title')
local run_state = vim.b[a].straps_status
check(listed(first, a).status == (run_state == 'running' and 'working' or run_state == 'idle' and 'idle' or 'unknown')
  and listed(first, a).as_of % 1 == 0 and listed(first, a).as_of > 1767139200000, 'a listed session carries its status and the time of the listing')
check(not first.opts.stdin:find('"open"', 1, true) and not first.opts.stdin:find('"parent"', 1, true) and body.mirror == nil,
  'without session_sync, a listed session carries no open list and no parent, and the input asks for no session records')
check(body.cwd == vim.fn.getcwd(-1, -1) and body.sections == nil, 'sync input carries the working directory and no sections')
check(not listed(first, child), 'a spawned child session is not listed')
check(listed(first, peer) and listed(first, peer).title == untitled_name, 'an untitled session is listed under its transcript basename')
local real = vim.uv.fs_realpath(vim.api.nvim_buf_get_name(a))
check(vim.b[a].straps_messenger_thread_id == vim.fn.sha256('straps-messenger thread\0' .. real):sub(1, 32),
  'a file-backed thread ID is the hash of its real transcript path')
local real_getcwd = vim.fn.getcwd
vim.fn.getcwd = function() return '/tmp/\255dir' end
finish(first, sync_output())
local wait = next_call('wait')
finish(wait, vim.json.encode({ status = 'empty' }))
local after_empty = next_call('sync')
vim.fn.getcwd = real_getcwd
check(input(after_empty).cwd == nil and input(after_empty).instance == body.instance, 'a working directory that is not valid UTF-8 is left out of the sync input')
check(follows(wait, after_empty), 'an empty wait result is followed by sync')
assert(state.set_session_title(vim.api.nvim_buf_get_name(a), 'Alpha renamed'))
finish(after_empty, sync_output())
wait = next_call('wait')
finish(wait, vim.json.encode({ status = 'ready' }))
local receive = next_call('receive')
finish(receive, vim.json.encode({ record(90, nil, 'v1 quiet') }))
local after_receive = next_call('sync')
settle()
check(noted('new message') == 0, 'with watch off, a receive shows no new-message notice')
check(listed(after_receive, a).title == 'Alpha renamed', 'a ready wait runs receive then sync, and a title change reaches it')

local alpha_path = vim.api.nvim_buf_get_name(a)
local alpha_thread = vim.b[a].straps_messenger_thread_id
finish(after_receive, sync_output({ more = true }))
local more = next_call('sync')
check(count_of('wait') == 2, 'more runs another sync before the next wait')
_G.inbound_hold = false
local requests_before = provider_requests
finish(more, sync_output({ deliver = { record(1, alpha_thread, 'phone start') } }))
wait_for(function() return provenance.get(a).latest == 'phone start' and provider_requests > requests_before end, 'idle delivery')
check(provenance.get(a).latest == 'phone start' and provider_requests == requests_before + 1,
  'a delivered phone message submits and starts an idle session')
wait_for(function() return not loop.running(a) end, 'run end')

_G.inbound_hold = true
local lines = vim.api.nvim_buf_get_lines(a, 0, -1, false)
local blank = to_sync()
finish(blank, sync_output({ deliver = { record(2, alpha_thread, '  ') } }))
settle()
check(noted('not delivered (empty message)') == 1 and vim.deep_equal(vim.api.nvim_buf_get_lines(a, 0, -1, false), lines),
  'blank phone text is refused without a transcript change')
steering.deliver(a, 'start a run', function() end)
check(loop.running(a), 'held provider keeps the run going')
local steer = to_sync()
local quote = ('b'):rep(32)
local before_answers = noted('straps-messenger: ')
finish(steer, sync_output({ deliver = {
  record(3, alpha_thread, 'phone steer'), phone_answer(70, alpha_thread, { request = quote, index = 1 }),
  phone_answer(71, alpha_thread, { request = quote, text = 'late' }), record(72, alpha_thread, 'quoted steer', quote),
} }))
settle()
local queue = vim.b[a].straps_steering
check(#queue == 2, 'without session_sync, a delivered session.answer stays out of chat')
check(noted('straps-messenger: ') == before_answers, 'without session_sync, a delivered session.answer is dropped without a notice')
check(queue[1].text == 'phone steer' and queue[1].phone == true and queue[2].text == 'quoted steer' and queue[2].phone == true,
  'quoted and unquoted phone messages each steer the running session once')
_G.inbound_hold = false
release()
wait_for(function() return not loop.running(a) end, 'steered run end')

local unmapped = to_sync()
finish(unmapped, sync_output({ deliver = { record(4, ('e'):rep(32)) }, undeliverable = {
  { record = record(5, alpha_thread), reason = 'clock' },
  { record = record(6, ('f'):rep(32)), reason = 'unlisted' },
  { record = record(7, alpha_thread), reason = 'cut' },
} }))
settle()
check(noted(('e'):rep(32) .. ' not delivered (session not open)') == 1, 'a delivered record for no open session is reported')
check(noted('Alpha renamed not delivered (message more than 24 hours old, or phone clock off)') == 1, 'clock reason names the session')
check(noted(('f'):rep(32) .. ' not delivered (session not open)') == 1, 'unlisted reason names the thread')
check(noted('Alpha renamed not delivered (session cut by the 64-session cap)') == 1, 'cut reason')

local deliver = steering.deliver
steering.deliver = function(_, _, on_result) on_result('appended') end
local appended = to_sync()
finish(appended, sync_output({ deliver = { record(8, alpha_thread) } }))
settle()
check(noted('is in the transcript, and no run started') == 1, 'appended result notifies')
steering.deliver = function(_, _, on_result) on_result('dropped', 'session stopped') end
local dropped = to_sync()
finish(dropped, sync_output({ deliver = { record(9, alpha_thread) } }))
settle()
check(noted('Alpha renamed not delivered (session stopped before the message could steer it)') == 1, 'dropped result notifies')
steering.deliver = function() error('deliver exploded') end
local raising = to_sync()
finish(raising, sync_output({ deliver = { record(12, alpha_thread) } }))
settle()
settle()
check(noted('not delivered (error:') == 1 and open('wait') ~= nil, 'a raising delivery is reported and the watch continues')
steering.deliver = deliver
local more_syncs = 0
local first_more = to_sync()
finish(first_more, sync_output({ more = true }))
more_syncs = 1
wait_for(function()
  local p = open('sync')
  if p then
    more_syncs = more_syncs + 1
    finish(p, sync_output({ more = true }))
  end
  return open('wait') ~= nil
end, 'wait after repeated more')
check(more_syncs == 16, 'a cycle runs at most 16 syncs while the helper reports more')
local threadless = to_sync()
local skipped = noted('Skipped invalid helper messages')
finish(threadless, sync_output({ deliver = { vim.tbl_extend('force', record(14, nil, 'no thread'), { type = 'session.send' }) } }))
settle()
check(noted('Skipped invalid helper messages') == skipped + 1 and provenance.get(a).latest ~= 'no thread', 'a delivered record without a thread is skipped')
local untyped = to_sync()
finish(untyped, sync_output({ deliver = { vim.tbl_extend('force', record(18, alpha_thread, 'other type'), { type = 'org.note' }) } }))
settle()
check(noted('Skipped invalid helper messages') == skipped + 2 and provenance.get(a).latest ~= 'other type',
  'a delivered record that is neither session.send nor session.answer is skipped')
local malformed = to_sync()
finish(malformed, vim.json.encode({ status = 'broken', deliver = { record(13, alpha_thread, 'salvaged delivery') } }))
wait_for(function() return provenance.get(a).latest == 'salvaged delivery' end, 'salvaged delivery')
check(provenance.get(a).latest == 'salvaged delivery', 'records in a malformed sync output are still delivered')
wait_for(function() return not loop.running(a) end, 'salvaged run end')
finish(to_sync(), sync_output())

local stranded = steering.stranded_phone
steering.stranded_phone = function(buf) return buf == a end
local cycle_one = to_sync()
finish(cycle_one, sync_output())
finish(to_sync(), sync_output())
settle()
check(noted('Alpha renamed not delivered (context transaction fault)') == 1, 'a stranded phone entry is reported once')
steering.stranded_phone = stranded

local before_unlisted = noted('not delivered (session not open)')
finish(to_sync(), sync_output({ undeliverable = { { record = record(10, alpha_thread), reason = 'unlisted' } } }))
settle()
check(noted('not delivered (session not open)') == before_unlisted + 1, 'unlisted records say that the session is not open')
finish(to_sync(), sync_output({ undeliverable = { { record = record(16, nil), reason = 'clock' } } }))
settle()
check(noted('Phone message for an unknown session not delivered') == 1, 'an undeliverable record without a thread names an unknown session')
finish(to_sync(), sync_output({ undeliverable = { { record = phone_answer(17, alpha_thread, { request = quote, index = 1 }), reason = 'clock' } } }))
settle()
check(noted('Phone answer for Alpha renamed dropped (message more than 24 hours old, or phone clock off).') == 1,
  'an undeliverable session.answer is reported as a dropped answer')

local slot = to_sync()
finish(slot, sync_output({ slots = 'unsupported' }))
settle()
check(messenger.status() == 'relay_unsupported', 'slots unsupported sets relay_unsupported')
finish(to_sync(), sync_output({ slots = 'unsupported' }))
settle()
check(noted('The relay does not support slots, so the phone lists no sessions. Upgrade the relay.') == 1, 'relay_unsupported notifies once')
finish(to_sync(), sync_output({ slots = 'failed', slots_error = 'relay returned 500' }))
finish(to_sync(), sync_output({ slots = 'retrying' }))
finish(to_sync(), sync_output({ slots = 'failed', slots_error = 'relay returned 500' }))
settle()
check(messenger.status() == 'retrying' and noted('Session state not published; retrying: relay returned 500') == 1,
  'slot failures set retrying and notify once per distinct error')
finish(to_sync(), sync_output({ slots = 'sent' }))
settle()
check(messenger.status() == 'running', 'sent slots clear retrying')
finish(to_sync(), sync_output({ cut = { alpha_thread } }))
finish(to_sync(), sync_output({ cut = { alpha_thread } }))
settle()
check(noted('other Neovims hold the first 64: Alpha renamed') == 1, 'cut notifies once per change')
finish(to_sync(), sync_output({ stale_seq = 2, pruned_new = 3 }))
settle()
check(noted('straps-messenger: 2 phone envelopes dropped as repeats') == 1 and noted('3 unread phone messages pruned') == 1,
  'stale_seq and pruned_new notify')
finish(to_sync(), sync_output({ dropped = 2 }))
finish(to_sync(), sync_output({ dropped = 1 }))
settle()
check(noted('2 phone envelopes dropped, because the helper could not decrypt or parse them.') == 1
  and noted('1 phone envelope dropped, because the helper could not decrypt or parse it.') == 1, 'each report of dropped envelopes warns')
local section_errors = { { name = 'org', error = 'no free slot' } }
finish(to_sync(), sync_output({ section_errors = section_errors }))
finish(to_sync(), sync_output({ section_errors = section_errors }))
settle()
check(noted('straps-messenger: Section org not published: no free slot') == 1, 'a section error that repeats at the next sync warns once')
finish(to_sync(), sync_output())
finish(to_sync(), sync_output({ section_errors = section_errors }))
settle()
check(noted('straps-messenger: Section org not published: no free slot') == 2, 'a section error that returns warns again')
do
  local before = noted('straps-messenger: Section ')
  local big, flat = { name = 'big', error = 'body exceeds 2048 bytes' }, { name = 'flat', error = 'body is not an object' }
  finish(to_sync(), sync_output({ section_errors = { section_errors[1], big, flat } }))
  settle()
  check(noted('straps-messenger: Section big not published: body exceeds 2048 bytes') == 1
    and noted('straps-messenger: Section flat not published: body is not an object') == 1 and noted('straps-messenger: Section ') == before + 2,
    'each newly listed section name shows one warning with its reason, and a name that was already reported shows none')
  finish(to_sync(), sync_output({ section_errors = { { name = 'big', error = 'no free slot' }, flat } }))
  settle()
  check(noted('straps-messenger: Section big not published: no free slot') == 1 and noted('straps-messenger: Section ') == before + 3,
    'a section whose reason changes warns again, and a section whose reason stays shows no warning')
  finish(to_sync(), sync_output())
  settle()
  local org_text, late = 'straps-messenger: Section org not published: no free slot', { name = 'late', error = 'body is not an object' }
  local org_before = noted(org_text)
  finish(to_sync(), sync_output({ section_errors = section_errors, sections_checked = true }))
  finish(to_sync(), sync_output({ slots = 'retrying', sections_checked = false }))
  finish(to_sync(), sync_output({ section_errors = section_errors, sections_checked = true }))
  settle()
  check(noted(org_text) == org_before + 1,
    'a section error stays remembered through a sync that did not check the sections, and the next full sync does not warn again')
  finish(to_sync(), sync_output({ slots = 'retrying', sections_checked = false, section_errors = { late } }))
  finish(to_sync(), sync_output({ section_errors = { section_errors[1], late }, sections_checked = true }))
  settle()
  check(noted('straps-messenger: Section late not published: body is not an object') == 1 and noted(org_text) == org_before + 1,
    'an error that a sync without a section check lists warns once and joins the remembered errors')
  finish(to_sync(), sync_output())
end
finish(to_sync(), sync_output({ reservations_left = 104858 }))
settle()
check(noted('of 1,048,576 left for this pair') == 0, '10 percent of the reservations is not reported as low')
finish(to_sync(), sync_output({ reservations_left = 104857 }))
finish(to_sync(), sync_output({ reservations_left = 104856 }))
settle()
check(noted('104857 send reservations of 1,048,576 left for this pair') == 1 and noted('of 1,048,576 left for this pair') == 1,
  'under 10 percent of the reservations warns once')
finish(to_sync(), sync_output())
finish(to_sync(), sync_output({ reservations_left = 1 }))
settle()
check(noted('1 send reservation of 1,048,576 left for this pair') == 1, 'low reservations warn again after the count recovered')
finish(to_sync(), sync_output({ pending = 3 }))
settle()
vim.cmd('MessengerWatch')
check(notes[#notes] == 'straps-messenger: Watch running. Phone sessions: running. 3 envelopes pending for the relay',
  'MessengerWatch reports the pending count of the last sync')
finish(to_sync(), sync_output())
settle()
vim.cmd('MessengerWatch')
check(notes[#notes] == 'straps-messenger: Watch running. Phone sessions: running', 'MessengerWatch reports no pending count once it is zero')

local holding = to_sync()
local held_syncs = count_of('sync')
holding.finished = vim.uv.hrtime()
finish(holding, sync_output({ held_ms = 100 }))
local held_wait = next_call('wait')
local follow_up = next_call('sync')
check(held_wait.killed and count_of('sync') == held_syncs + 1 and (follow_up.started - holding.finished) / 1e6 >= 50,
  'when a sync reports held_ms, Neovim ends the next wait once that time has passed and runs one more sync')
finish(follow_up, sync_output())
local unheld_wait = next_call('wait')
vim.wait(100, function() return false end, 5)
check(not unheld_wait.killed and count_of('sync') == held_syncs + 1, 'a sync without held_ms schedules no further sync')

local section_syncs = count_of('sync')
check(messenger.section('org', { n = 1 }) == true, 'section accepts an object body')
local with_section = next_call('sync')
check(unheld_wait.killed and vim.deep_equal(input(with_section).sections, { org = { n = 1 } }), 'a section call ends the wait, and the sync carries the body')
finish(with_section, sync_output())
local section_wait = next_call('wait')
settle()
check(count_of('sync') == section_syncs + 1 and not section_wait.killed, 'while a wait runs, one section call causes one sync')
local kept = to_sync()
check(input(kept).sections.org.n == 1, 'a section stays in later syncs')
finish(kept, sync_output())
check(messenger.section('org', {}) == true, 'section accepts an empty body')
local emptied = next_call('sync')
check(emptied.opts.stdin:find('"org":{}', 1, true) ~= nil, 'an empty section body is sent as an object')
finish(emptied, sync_output())
check(messenger.section('org', { t = ('x'):rep(2040) }) == true, 'section accepts a body of 2,048 encoded bytes')
finish(next_call('sync'), sync_output())
check(messenger.section('org', nil) == true, 'section with nil removes the section')
local removed = next_call('sync')
check(input(removed).sections == nil, 'a removed section leaves the sync input')
finish(removed, sync_output())
local refused_wait = next_call('wait')
for _, name in ipairs({ 'sessions', 'machine', 'stats' }) do
  check(select(2, messenger.section(name, { n = 1 })) == 'the sessions, machine and stats sections belong to straps-messenger', 'section refuses the name ' .. name)
end
for _, name in ipairs({ '', 'Upper', ('a'):rep(65), 7 }) do
  check(select(2, messenger.section(name, { n = 1 })):find('name must hold 1 to 64 characters', 1, true) ~= nil,
    'section refuses a malformed name: ' .. tostring(name))
end
check(select(2, messenger.section('org', { t = ('x'):rep(2041) })) == 'body exceeds 2,048 encoded bytes', 'section returns an error for a body of 2,049 encoded bytes')
check(select(2, messenger.section('org', { 1, 2 })):find('body must be a table that encodes as a JSON object', 1, true) ~= nil, 'section refuses a list body')
check(select(2, messenger.section('org', 'text')):find('body must be a table', 1, true) ~= nil, 'section refuses a body that is not a table')
do
  local function refusal(body) return select(2, messenger.section('org', body)) end
  check(refusal({ [2] = 1 }) == 'body must be a table that encodes as a JSON object' and refusal({ 1, k = 2 }) == refusal({ [2] = 1 }),
    'section refuses a top-level table with a key that is not a string')
  check(refusal({ a = { [2] = 1 } }) == 'body holds a list with holes', 'section refuses a body that holds a list with holes')
  check(refusal({ a = { b = { 1, k = 2 } } }) == 'body holds a table that mixes list and string keys',
    'section refuses a body that holds a table with list and string keys')
  check(refusal(nest(33)) == 'body nests deeper than 32 levels', 'section refuses a body nested 33 levels')
end
check(select(2, messenger.emit(nil, 'org.ping', { n = 1 })) == 'session_sync is not active', 'emit is refused without session_sync')
settle()
check(not refused_wait.killed and open('sync') == nil, 'a refused section call causes no sync')
finish(refused_wait, vim.json.encode({ status = 'empty' }))
local after_refusals = next_call('sync')
check(input(after_refusals).sections == nil, 'a refused section call stores nothing')
finish(after_refusals, sync_output())
do
  next_call('wait')
  local accepted = 0
  for n = 1, 13 do
    if messenger.section(('ext%02d'):format(n), { n = n }) == true then accepted = accepted + 1 end
  end
  local thirteen = next_call('sync')
  check(accepted == 13 and vim.tbl_count(input(thirteen).sections) == 13, 'section accepts 13 names')
  finish(thirteen, sync_output())
  local full_wait = next_call('wait')
  local fourteenth, fourteenth_error = messenger.section('ext14', { n = 14 })
  check(fourteenth == nil and fourteenth_error == 'this Neovim holds 13 sections already; the helper has 16 slots and uses three for sessions, machine and stats',
    'section refuses a 14th name with an error')
  settle()
  check(not full_wait.killed and open('sync') == nil, 'a refused 14th name causes no sync')
  check(messenger.section('ext13', { n = 130 }) == true, 'with 13 names stored, section accepts a new body for one of them')
  local replaced = next_call('sync')
  check(vim.tbl_count(input(replaced).sections) == 13 and input(replaced).sections.ext13.n == 130 and input(replaced).sections.ext14 == nil,
    'the sync after a refused 14th name carries the 13 stored sections')
  finish(replaced, sync_output())
  next_call('wait')
  messenger.section('ext01', nil)
  check(messenger.section('ext14', { n = 14 }) == true, 'after one name is removed, section accepts another name')
  finish(next_call('sync'), sync_output())
  next_call('wait')
  for n = 2, 14 do messenger.section(('ext%02d'):format(n), nil) end
  local cleared = next_call('sync')
  check(input(cleared).sections == nil, 'removing every name leaves the sync input without sections')
  finish(cleared, sync_output())
end
do
  next_call('wait')
  local groups = require('straps.process_group')
  local live = require('straps_messenger.live')
  local real_roots, real_listener, listener = groups.roots, groups.on_roots_changed, nil
  groups.on_roots_changed = function(callback)
    listener = callback
    real_listener(callback)
  end
  local parent, child = session('live parent'), session('live child')
  vim.b[child].straps_parent = parent
  local plain = vim.api.nvim_create_buf(false, true)
  local roots = { { pid = 101, bufnr = parent }, { pid = 102, bufnr = child }, { pid = 103, bufnr = plain } }
  groups.roots = function() return roots end
  local file = ('%s/roots-%s.json'):format(helper_state, vim.g.straps_messenger_instance)
  local function saved()
    local ok, lines = pcall(vim.fn.readfile, file)
    return ok and vim.json.decode(table.concat(lines)).roots or nil
  end
  local function resync(fields)
    user('StrapsStatusChanged', { bufnr = parent, status = 'idle' })
    finish(next_call('sync'), sync_output(fields))
    next_call('wait')
    settle()
  end
  resync()
  check(open('live') == nil and saved() == nil, 'a sync result without live_ms starts no live process and writes no roots')
  resync({ live_ms = 60000 })
  local first = next_call('live')
  check(first.opts.stdin == true and first.opts.timeout == nil and first.argv[3] == helper_state,
    'live runs with an open input, no timeout and the state directory')
  local thread = vim.b[parent].straps_messenger_thread_id
  check(vim.deep_equal(saved(), { { pid = 101, thread = thread }, { pid = 102, thread = thread } }),
    'the roots file names each session process, puts a child session under the listed parent and leaves out other buffers')
  check(vim.uv.fs_stat(file).mode % 512 == 384, 'the roots file has mode 0600')
  resync({ live_ms = 60000 })
  check(count_of('live') == 1, 'a second live_ms starts no second live process')
  roots = {}
  local tracked = groups.track(vim.fn.getpid(), function() return false end, function() end, parent)
  check(vim.wait(1000, function() return #saved() == 0 end, 5), 'a change of the processes during the lease rewrites the roots file')
  tracked.close()
  settle()
  roots = { { pid = 104, bufnr = parent } }
  finish(first, '{"status":"busy"}')
  settle()
  resync({ live_ms = 60000 })
  check(count_of('live') == 2 and saved()[1].pid == 104, 'after busy the next live_ms starts live again')
  finish(open('live'), '{"status":"ended"}')
  settle()
  check(count_of('live') == 2, 'live that ended without a renewal stays off until the next live_ms')
  resync({ live_ms = 60000 })
  check(count_of('live') == 3 and noted('Live machine data stopped') == 0, 'after ended the next live_ms starts live again without a notice')
  resync({ live_ms = 60000 })
  finish(open('live'), '{"status":"ended"}')
  settle()
  check(count_of('live') == 4, 'live that ends after a renewal starts again at once')
  local loop_now, passed = vim.uv.now, 0
  vim.uv.now = function() return loop_now() + passed end
  finish(open('live'), '{"status":"failed","error":"relay slot write returned 401"}')
  settle()
  resync({ live_ms = 60000 })
  check(count_of('live') == 4 and noted('Live machine data stopped: relay slot write returned 401') == 1, 'after failed live waits before it starts again')
  passed = passed + live.retry_ms
  resync({ live_ms = 60000 })
  check(count_of('live') == 5, 'after the pause live starts again')
  finish(open('live'), '{"status":"ended"}')
  settle()
  resync({ live_ms = 60000 })
  finish(open('live'), '{"status":"failed","error":"relay slot write returned 401"}')
  settle()
  check(noted('Live machine data stopped: relay slot write returned 401') == 2, 'a failure that returns after live ended normally shows its notice again')
  passed = passed + live.retry_ms
  resync({ live_ms = 60000 })
  finish(open('live'), '{"status":"failed","error":"relay slot write returned 401"}')
  settle()
  check(noted('Live machine data stopped: relay slot write returned 401') == 2, 'the same failure twice in a row shows one notice')
  passed = passed + live.retry_ms
  resync({ live_ms = 60000 })
  finish(open('live'), 'broken', 1)
  settle()
  check(noted('Live machine data stopped: broken') == 1, 'a nonzero exit shows its error output')
  passed = passed + live.retry_ms
  resync({ live_ms = 60000 })
  local killed = open('live')
  killed.done = true
  killed.exit({ code = 0, signal = 9 })
  settle()
  check(noted('Live machine data stopped: the helper exited with code 0 and signal 9') == 1, 'a live process that a signal ends shows the signal')
  passed = passed + live.retry_ms
  resync({ live_ms = 60000 })
  finish(open('live'), '{}')
  settle()
  check(noted('Live machine data stopped: the helper returned an invalid result') == 1, 'an unknown live result shows a notice')
  passed = passed + live.retry_ms
  local test_system = vim.system
  vim.system = function(argv, ...)
    assert(argv[4] ~= 'live', 'no such program')
    return test_system(argv, ...)
  end
  resync({ live_ms = 60000 })
  vim.system = test_system
  check(noted('Live machine data stopped: cannot start the helper') == 1, 'a helper that cannot start shows a notice')
  passed = passed + live.retry_ms
  resync({ live_ms = 40 })
  check(vim.wait(1000, function() return saved() == nil end, 5), 'the roots file is deleted when the lease ends')
  check(listener == nil, 'the end of the lease removes the process listener')
  resync({ live_ms = 60000 })
  local last = open('live')
  live.stop_ms = 30
  vim.fn.delete(file)
  vim.fn.mkdir(file)
  resync({ live_ms = 60000 })
  resync({ live_ms = 60000 })
  check(noted('Session processes not shared with the phone: cannot write ' .. file) == 1, 'a roots file that cannot be written shows one warning')
  check(vim.fn.glob(file .. '.*.tmp') == '', 'a failed write of the roots file leaves no temporary file')
  vim.fn.delete(file, 'd')
  resync({ live_ms = 60000 })
  vim.fn.delete(file)
  vim.fn.mkdir(file)
  resync({ live_ms = 60000 })
  check(noted('Session processes not shared with the phone: cannot write ' .. file) == 2, 'a write failure after a recovery shows the warning again')
  vim.fn.delete(file, 'd')
  resync({ live_ms = 60000 })
  check(count_of('live') == 11 and saved() ~= nil, 'a new live_ms writes the roots again and keeps the running live process')
  vim.api.nvim_create_autocmd('User', { pattern = 'LiveTestStop', once = true, callback = function() setup({ inbound_sessions = false }) end })
  user('LiveTestStop')
  check(last.closed == true and not last.killed and saved() == nil, 'setup without inbound_sessions closes the input of live and deletes the roots file')
  local signal
  function last.kill(_, number) signal = number end
  check(vim.wait(1000, function() return signal == 15 end, 5), 'a live process that does not end after its input closes gets SIGTERM')
  live.stop_ms = 3000
  finish(last, '{"status":"ended"}')
  close_all()
  setup()
  finish(next_call('inbox'), '[]')
  finish(next_call('sync'), sync_output({ live_ms = 60000 }))
  local leaving = next_call('live')
  unpair()
  finish(next_call('wait'), 'gone', 1)
  check(vim.wait(1000, function() return leaving.closed == true and saved() == nil end, 5), 'a lost pairing closes the input of live and deletes the roots file')
  leaving.done = true
  close_all()
  pair()
  setup()
  finish(next_call('inbox'), '[]')
  groups.roots, groups.on_roots_changed = nil, nil
  finish(next_call('sync'), sync_output({ live_ms = 60000 }))
  local without = next_call('live')
  check(without ~= nil and saved() == nil, 'with a Straps that lists no processes live runs without a roots file')
  without.done = true
  groups.roots, groups.on_roots_changed = real_roots, real_listener
  vim.uv.now = loop_now
  for _, buf in ipairs({ parent, child, plain }) do vim.api.nvim_buf_delete(buf, { force = true }) end
  close_all()
  setup()
  finish(next_call('inbox'), '[]')
  finish(next_call('sync'), sync_output())
end


do
  next_call('wait')
  local floats = {}
  for n = 1, 340 do floats[n] = 1e-05 end
  check(messenger.section('org.floats', { v = floats }) == true and messenger.section('org.deep', nest(32)) == true
    and messenger.section('org.list', { a = { 1, { b = {} } } }) == true,
    'section accepts 340 numbers that take 2,046 bytes in the Lua encoding, a body nested 32 levels and a body that holds a list without holes')
  local built = next_call('sync')
  local fake_state = dir .. '/fake'
  vim.fn.mkdir(fake_state, 'p')
  vim.fn.writefile({ 'normal' }, fake_state .. '/mode')
  local faked = real_system({ root .. '/tests/plugin/fake-helper', '--state', fake_state, 'sync' }, { stdin = built.opts.stdin, text = true }):wait()
  check(faked.code == 0 and #input(built).sessions > 0 and input(built).cwd ~= nil and vim.tbl_count(input(built).sections) == 3
    and vim.deep_equal(input(built).sections['org.deep'], nest(32)),
    'the fake helper process accepts a sync input that the extension builds with sessions, a working directory and three sections')
  local left_out = { { name = 'org.floats', error = 'body exceeds 2048 bytes' } }
  local output = sync_output({ section_errors = left_out })
  local real_helper = vim.env.MESSENGER_REAL_HELPER
  if real_helper and real_helper ~= '' then
    local real_state = dir .. '/real/state'
    vim.fn.mkdir(dir .. '/real', 'p')
    local provisioned = real_system({ real_helper, '--state', real_state, 'provision', 'https://localhost:1', '127.0.0.1:9' }, { text = true }):wait()
    local paired = real_system({ real_helper, '--state', real_state, 'init' },
      { stdin = vim.json.encode(vim.json.decode(provisioned.stdout).editor), text = true }):wait()
    assert(paired.code == 0, 'the real helper did not take the pairing: ' .. paired.stderr)
    local real = real_system({ real_helper, '--state', real_state, 'sync' }, { stdin = built.opts.stdin, text = true }):wait()
    local result = real.code == 0 and vim.json.decode(real.stdout) or {}
    check(real.code == 0 and result.status == 'ok' and vim.deep_equal(result.section_errors, left_out),
      'the real helper exits 0 for a sync input from the extension with a section that passes 2,048 bytes in the helper encoding, and names that section')
    local saved = vim.json.decode(table.concat(vim.fn.readfile(real_state .. '/state.json'), '\n')).instances[1]
    check(#saved.sessions == #input(built).sessions and saved.sections['org.floats'] == nil and saved.sections['org.deep'] ~= nil
      and saved.sections['org.list'] ~= nil, 'the real helper registers the sessions and the other sections of that input')
    output = real.stdout
  end
  finish(built, output)
  settle()
  check(noted('straps-messenger: Section org.floats not published: body exceeds 2048 bytes') == 1,
    'a section that the helper leaves out shows one warning that names the section and the reason')
  finish(to_sync(), output)
  settle()
  check(noted('Section org.floats not published') == 1, 'a section that the helper leaves out at every sync shows its warning once')
  next_call('wait')
  for _, name in ipairs({ 'org.floats', 'org.deep', 'org.list' }) do messenger.section(name, nil) end
  finish(next_call('sync'), sync_output())
end

local function synced_status(event)
  next_call('wait')
  event()
  local p = next_call('sync')
  local status = listed(p, a).status
  finish(p, sync_output())
  return status
end
local function run_state(value)
  vim.b[a].straps_status = value
  user('StrapsStatusChanged', { bufnr = a, status = value })
end
check(synced_status(function() run_state('running') end) == 'working', 'a status change ends the wait, and a running session reports working')
check(synced_status(function() user('StrapsBlocked', { bufnr = a, kind = 'question' }) end) == 'blocked', 'StrapsBlocked reports blocked')
check(synced_status(function() run_state('idle') end) == 'blocked', 'a blocked session stays blocked through a run state change')
check(synced_status(function() user('StrapsUnblocked', { bufnr = a }) end) == 'idle', 'StrapsUnblocked returns to the run state')
check(synced_status(function() run_state(nil) end) == 'unknown', 'a session without a run state reports unknown')
run_state('idle')
finish(next_call('sync'), sync_output())

local failing = to_sync()
finish(failing, 'fake failure', 7)
local after_fail = next_call('wait')
check(follows(failing, after_fail), 'a sync error goes on to the next wait')
finish(after_fail, vim.json.encode({ status = 'empty' }))
finish(next_call('sync'), 'timeout', 124)
finish(to_sync(), 'timeout', 124)
finish(to_sync(), 'timeout', 124)
settle()
check(noted('Watch retrying after errors: Helper failed (124)') == 1, 'repeated timeouts are reported once')
check(messenger.status() == 'retrying', 'repeated watch errors report status retrying')
finish(to_sync(), sync_output())
settle()
check(messenger.status() == 'running', 'a sync success clears retrying caused by sync errors')
local wait_fail = next_call('wait')
finish(wait_fail, 'relay busy', 7)
local between = next_call('sync')
check(follows(wait_fail, between), 'a failed wait runs sync before the next wait')
finish(between, sync_output())
finish(next_call('wait'), 'relay busy', 7)
finish(next_call('sync'), sync_output())
local third_fail = next_call('wait')
finish(third_fail, 'relay busy', 7)
settle()
check(messenger.status() == 'retrying' and noted('Watch retrying after errors: Helper failed (7)') == 1,
  'wait errors reach retrying although each sync between them succeeds')
local backoff_sync = next_call('sync')
check(follows(third_fail, backoff_sync), 'a wait in backoff still runs sync before the next wait')
finish(backoff_sync, sync_output())
settle()
check(messenger.status() == 'retrying', 'a sync success does not clear retrying caused by wait errors')
finish(next_call('wait'), 'relay busy', 7)
finish(next_call('sync'), sync_output())
settle()
check(noted('Watch retrying after errors: Helper failed (7)') == 1, 'further wait errors are not reported again')
for _ = 1, 3 do
  finish(next_call('wait'), 'relay busy', 7)
  finish(next_call('sync'), 'sync broke', 9)
end
settle()
check(noted('Watch retrying after errors: Helper failed (9)') == 1, 'sync errors during wait retrying are reported with their own reason')
finish(next_call('wait'), 'relay busy', 7)
finish(next_call('sync'), sync_output())
settle()
check(messenger.status() == 'retrying', 'a recovered sync keeps retrying while wait errors remain')
finish(next_call('wait'), vim.json.encode({ status = 'empty' }))
settle()
check(messenger.status() == 'running', 'a successful wait clears retrying caused by wait errors')
finish(next_call('sync'), sync_output())

local hidden = state.new_session()
local hidden_path = vim.api.nvim_buf_get_name(hidden)
local saved_lines = vim.fn.readfile(hidden_path)
vim.fn.delete(hidden_path)
local missing = to_sync()
check(not listed(missing, hidden) and vim.b[hidden].straps_messenger_thread_id == nil, 'a session whose transcript is not on disk is not listed')
finish(missing, sync_output())
vim.fn.writefile(saved_lines, hidden_path)
local written = to_sync()
check(listed(written, hidden) ~= nil, 'a session is listed once its transcript exists')
finish(written, sync_output())
vim.cmd('bunload! ' .. hidden)
local unloaded = to_sync()
check(not listed(unloaded, hidden), 'an unloaded session leaves the next sync')
finish(unloaded, sync_output())
local wiped = state.new_session()
local before_wipe = to_sync()
local wiped_thread = vim.b[wiped].straps_messenger_thread_id
check(listed(before_wipe, wiped) ~= nil, 'a new session is listed')
finish(before_wipe, sync_output())
vim.api.nvim_buf_delete(wiped, { force = true })
local after_wipe = to_sync()
local still = false
for _, item in ipairs(input(after_wipe).sessions) do if item.thread == wiped_thread then still = true end end
check(not still, 'a wiped session leaves the next sync')
finish(after_wipe, sync_output())
local dup_a, dup_b = state.new_session(), state.new_session()
finish(to_sync(), sync_output())
vim.b[dup_a].straps_last_focus, vim.b[dup_b].straps_last_focus = 900002, 900002
vim.b[dup_a].straps_messenger_thread_id = vim.b[dup_b].straps_messenger_thread_id
local dup_thread = vim.b[dup_b].straps_messenger_thread_id
local dup_sync = to_sync()
local copies = 0
for _, item in ipairs(input(dup_sync).sessions) do
  if item.thread == dup_thread then copies = copies + 1 end
end
check(copies == 1 and listed(dup_sync, dup_b).title == vim.fs.basename(vim.api.nvim_buf_get_name(dup_b)),
  'a duplicate thread ID is listed once, for the first session in focus order')
finish(dup_sync, sync_output({ deliver = { record(15, dup_thread, 'to the listed duplicate') } }))
wait_for(function() return provenance.get(dup_b).latest == 'to the listed duplicate' end, 'duplicate delivery')
check(provenance.get(dup_b).latest == 'to the listed duplicate' and provenance.get(dup_a).latest == nil,
  'a message to a duplicate thread ID reaches the listed session')
wait_for(function() return not loop.running(dup_b) end, 'duplicate run end')
finish(to_sync(), sync_output())
settle()
check(noted('another session holds their thread') == 1, 'a duplicate thread ID notifies once')
vim.api.nvim_buf_delete(dup_a, { force = true })
vim.api.nvim_buf_delete(dup_b, { force = true })

local held = to_sync()
local old_generation = #calls
local instance = vim.g.straps_messenger_instance
setup()
local new_inbox = next_call('inbox')
check(vim.g.straps_messenger_instance == instance, 'a second setup reuses the instance ID')
finish(held, sync_output({ deliver = { record(11, alpha_thread, 'held delivery') } }))
wait_for(function() return provenance.get(a).latest == 'held delivery' end, 'held delivery')
check(provenance.get(a).latest == 'held delivery', 'a sync held during stop_watch still delivers its records')
settle()
local stray = 0
for i = old_generation + 1, #calls do if calls[i] ~= new_inbox then stray = stray + 1 end end
check(stray == 0, 'the stopped watch starts no further step')
finish(new_inbox, '[]')
local in_flight = next_call('sync')
local before_leave = #calls
setup({ inbound_sessions = false })
vim.wait(50, function() return false end, 5)
check(#calls == before_leave, 'leave waits for the in-flight sync')
finish(in_flight, sync_output())
local leave = next_call('sync')
check(vim.islist(input(leave).waiting) and #input(leave).waiting == 0, 'leave sends an empty waiting list')
check(#calls == before_leave + 1 and input(leave).leave == true and #input(leave).sessions == 0 and leave.argv[3] == helper_state,
  'turning the option off runs a leave with the previous settings after the in-flight sync')
finish(leave, vim.json.encode({ status = 'ok', slots = 'unchanged', cut = {} }))
check(inbound_autocmds() == 0, 'setup with the option off leaves no inbound autocmd')
check(messenger.status() == 'off', 'status off')

setup()
finish(next_call('inbox'), '[]')
local first_sync = next_call('sync')
setup()
finish(next_call('inbox'), '[]')
local second_sync
wait_for(function()
  for _, p in ipairs(calls) do if p.command == 'sync' and not p.done and p ~= first_sync then second_sync = p end end
  return second_sync ~= nil
end, 'second sync')
finish(first_sync, sync_output())
settle()
local overlap = #calls
setup({ inbound_sessions = false })
vim.wait(50, function() return false end, 5)
check(#calls == overlap, 'leave waits for every in-flight sync across setups')
finish(second_sync, sync_output())
local overlap_leave = next_call('sync')
check(input(overlap_leave).leave == true, 'leave runs after the last in-flight sync')
finish(overlap_leave, vim.json.encode({ status = 'ok', slots = 'unchanged', cut = {} }))
close_all()

setup()
finish(next_call('inbox'), '[]')
local s1 = next_call('sync')
local race_start = #calls
setup({ inbound_sessions = false })
setup()
finish(next_call('inbox'), '[]')
local s2
wait_for(function()
  for _, p in ipairs(calls) do if p.command == 'sync' and not p.done and p ~= s1 then s2 = p end end
  return s2 ~= nil
end, 'sync after reactivation')
finish(s1, sync_output())
finish(s2, sync_output())
settle()
local leaves = 0
for i = race_start + 1, #calls do if calls[i].command == 'sync' and input(calls[i]).leave then leaves = leaves + 1 end end
check(leaves == 0 and open('wait') ~= nil, 'reactivating with the same paths cancels a queued leave')
setup()
finish(next_call('inbox'), '[]')
finish(next_call('sync'), sync_output())
setup({ helper = helper .. '-new' })
local helper_moved = next_call('sync')
check(input(helper_moved).leave == true and helper_moved.argv[1] == helper, 'changing the helper runs a leave with the previous helper')
finish(helper_moved, vim.json.encode({ status = 'ok', slots = 'unchanged', cut = {} }))
check(next_call('inbox').argv[1] == helper .. '-new', 'the new setup watches with the new helper')
setup({ inbound_sessions = false })
finish(next_call('sync'), vim.json.encode({ status = 'ok', slots = 'unchanged', cut = {} }))
close_all()

package.loaded.straps_messenger = nil
local reloaded = require('straps_messenger')
reloaded._timing.retry_ms, reloaded._timing.fast_ms, reloaded._timing.refresh_ms = 10, -1, 0
reloaded.setup({ helper = helper, state = helper_state, inbound_sessions = true })
finish(next_call('inbox'), '[]')
local reloaded_sync = next_call('sync')
check(reloaded ~= messenger and input(reloaded_sync).instance == instance, 'the instance ID survives a module reload')
finish(reloaded_sync, sync_output())
reloaded.setup({ helper = helper, state = helper_state, inbound_sessions = false })
finish(next_call('sync'), vim.json.encode({ status = 'ok', slots = 'unchanged', cut = {} }))
close_all()
package.loaded.straps_messenger = messenger

local other_state = dir .. '/other-state'
vim.fn.mkdir(other_state, 'p')
vim.fn.writefile({ '{}' }, other_state .. '/state.json')
setup()
finish(next_call('inbox'), '[]')
finish(next_call('sync'), sync_output())
setup({ state = other_state })
local moved = next_call('sync')
check(input(moved).leave == true and moved.argv[3] == helper_state, 'changing the state path runs a leave against the previous state')
finish(moved, vim.json.encode({ status = 'ok', slots = 'unchanged', cut = {} }))
local moved_inbox = next_call('inbox')
check(moved_inbox.argv[3] == other_state, 'the new setup watches the new state path')
setup({ inbound_sessions = false })
finish(next_call('sync'), vim.json.encode({ status = 'ok', slots = 'unchanged', cut = {} }))
close_all()

setup()
finish(next_call('inbox'), '[]')
finish(next_call('sync'), sync_output())
local running_wait = next_call('wait')
check(not pcall(setup, { inbound_sessions = 'yes' }), 'invalid option refused on a second setup')
local stranded_phone = steering.stranded_phone
steering.stranded_phone = nil
local refused_old = not pcall(setup)
steering.stranded_phone = stranded_phone
check(refused_old, 'setup refuses a Straps revision without steering.stranded_phone')
check(not running_wait.killed and inbound_autocmds('VimLeavePre') == 1 and inbound_autocmds('FocusGained') == 1,
  'an invalid option leaves the watch and autocmds in place')
setup()
setup()
check(inbound_autocmds('VimLeavePre') == 1 and inbound_autocmds('FocusGained') == 1, 'repeated setup keeps one of each autocmd')
local inboxes = count_of('inbox')
vim.api.nvim_exec_autocmds('FocusGained', {})
vim.cmd('MessengerWatch')
settle()
check(count_of('inbox') == inboxes, 'a trigger while active starts no second watch')
finish(next_call('inbox'), '[]')
finish(next_call('sync'), sync_output({ live_ms = 60000 }))
calls.exiting_live = next_call('live')
calls.roots_path = ('%s/roots-%s.json'):format(helper_state, vim.g.straps_messenger_instance)
assert(vim.uv.fs_stat(calls.roots_path), 'the roots file was not written')
messenger.section('exit', { n = 1 })
local exiting = next_call('sync')
local leaving = #calls
vim.api.nvim_exec_autocmds('VimLeavePre', { group = 'straps_messenger.inbound' })
check(#calls == leaving + 1 and calls[#calls].command == 'sync' and input(calls[#calls]).leave == true, 'VimLeavePre runs a leave')
check(exiting.waited ~= nil and exiting.waited.calls == leaving and exiting.waited.timeout == 1000,
  'VimLeavePre waits at most one second for the sync in flight to end, before it starts the leave')
check(calls[#calls].waited ~= nil and calls[#calls].waited.timeout == 3000, 'VimLeavePre waits at most three seconds for the leave')
check(calls.exiting_live.closed == true and not vim.uv.fs_stat(calls.roots_path), 'VimLeavePre closes the input of live and deletes the roots file')
calls.exiting_live.done = true
finish(exiting, sync_output())
next_call('wait')
messenger.section('exit', nil)
finish(next_call('sync'), sync_output())

unpair()
finish(next_call('wait'), 'fake failure', 7)
settle()
check(messenger.status() == 'unpaired' and inbound_autocmds('VimLeavePre') == 0, 'a watch error with state.json removed deactivates')
local idle_calls = #calls
vim.wait(100, function() return false end, 5)
check(#calls == idle_calls, 'deactivated feature runs no helper')
messenger._timing.unpaired_ms = 60000
local timers = active_timers()
setup()
setup()
check(active_timers() == timers, 'repeated unpaired setup keeps one timer')
messenger._timing.unpaired_ms = 30
pair()
vim.api.nvim_exec_autocmds('FocusGained', {})
finish(next_call('inbox'), '[]')
check(messenger.status() == 'running', 'FocusGained activates after pairing')
finish(next_call('sync'), sync_output({ live_ms = 60000 }))
calls.old_live = next_call('live')
messenger.section('old', { n = 1 })
local old = next_call('sync')
finish(old, 'straps-message-client: unknown command', 1)
settle()
check(messenger.status() == 'helper_too_old' and noted('need a straps-message-client with the sync command') == 1, 'helper_too_old notifies')
check(calls.old_live.closed == true and not vim.uv.fs_stat(calls.roots_path), 'helper_too_old closes the input of live and deletes the roots file')
calls.old_live.done = true
messenger.section('old', nil)
check(inbound_autocmds('VimLeavePre') == 0 and open('wait') == nil, 'helper_too_old stops the watch when watch is false')
vim.api.nvim_exec_autocmds('FocusGained', {})
settle()
check(open('inbox') == nil and noted('need a straps-message-client') == 1, 'FocusGained does not reactivate a too-old helper')
setup({ watch = true })
finish(next_call('inbox'), '[]')
finish(next_call('sync'), 'straps-message-client: unknown command', 1)
local plain_wait = next_call('wait')
finish(plain_wait, vim.json.encode({ status = 'ready' }))
finish(next_call('receive'), vim.json.encode({ record(20, nil, 'v1 one'), record(21, alpha_thread), record(22, nil, 'v1 two') }))
local plain_wait2 = next_call('wait')
check(open('sync') == nil and plain_wait2 ~= nil, 'with watch on, a too-old helper keeps the watch without sync')
check(noted('2 new messages. Run') == 1, 'the notice counts only note.reply records')

setup({ watch = true })
finish(next_call('inbox'), vim.json.encode({ record(30, nil) }))
finish(next_call('sync'), sync_output())
finish(next_call('wait'), vim.json.encode({ status = 'ready' }))
local page = {}
for n = 50, 35, -1 do page[#page + 1] = record(n, alpha_thread) end
finish(next_call('receive'), vim.json.encode(page))
finish(next_call('sync'), sync_output())
settle()
check(noted('new message') == 1, 'a full page of session messages shows no notice')
finish(next_call('wait'), vim.json.encode({ status = 'ready' }))
local mixed = {}
for n = 80, 65, -1 do mixed[#mixed + 1] = record(n, n % 2 == 0 and alpha_thread or nil) end
finish(next_call('receive'), vim.json.encode(mixed))
finish(next_call('sync'), sync_output())
settle()
check(noted('8+ new messages. Run') == 1, 'a full mixed page counts note.reply records and marks the page full')
finish(next_call('wait'), 'straps-message-client: unknown command', 1)
local polled = next_call('receive')
check(messenger.status() == 'watch_unsupported', 'unsupported watch reports watch_unsupported')
finish(polled, '[]')
local polled_sync = next_call('sync')
check(follows(polled, polled_sync), 'with the watch unsupported, the poll timer runs receive then sync')
finish(polled_sync, 'fake failure', 7)
for _ = 1, 2 do
  finish(next_call('receive'), '[]')
  finish(next_call('sync'), 'fake failure', 7)
end
settle()
check(messenger.status() == 'retrying', 'poll mode reports retrying after repeated sync errors')
local polled_after = next_call('receive')
check(follows(calls[#calls - 1], polled_after), 'poll mode keeps receiving while sync fails')
finish(polled_after, '[]')
messenger._timing.poll_ms = 1000
local poll_armed = vim.uv.hrtime()
finish(next_call('sync'), sync_output())
settle()
check(messenger.status() == 'watch_unsupported', 'poll mode keeps watch_unsupported after recovering from errors')
vim.wait(500, function() return false end, 5)
local poll_syncs, poll_receives = count_of('sync'), count_of('receive')
messenger.section('org', { n = 2 })
local poll_refresh = next_call('sync')
check(input(poll_refresh).sections.org.n == 2 and count_of('receive') == poll_receives, 'in polling mode, a refresh runs sync without a receive')
messenger.section('org', { n = 3 })
settle()
check(count_of('sync') == poll_syncs + 1, 'a refresh during a sync starts no second sync at once')
finish(poll_refresh, sync_output())
local poll_second = next_call('sync')
check(input(poll_second).sections.org.n == 3 and follows(poll_refresh, poll_second), 'a refresh during a sync runs one more sync after it')
finish(poll_second, sync_output({ held_ms = 20 }))
local poll_held = next_call('sync')
check(follows(poll_second, poll_held), 'in polling mode, held_ms runs one more sync')
finish(poll_held, sync_output())
messenger.section('org', nil)
local poll_last = next_call('sync')
finish(poll_last, sync_output())
vim.wait(100, function() return false end, 5)
check(count_of('sync') == poll_syncs + 4 and count_of('receive') == poll_receives, 'in polling mode, each refresh causes exactly one sync')
local poll_due = next_call('receive')
local poll_elapsed = (poll_due.started - poll_armed) / 1e6
check(follows(poll_last, poll_due) and poll_elapsed >= 990 and poll_elapsed < 1400, 'refreshes leave the time of the next poll unchanged')
messenger._timing.poll_ms = 30
check(count_of('send') == 0, 'without session_sync, no record is sent')

setup()
finish(next_call('inbox'), '[]')
finish(next_call('sync'), sync_output())
local list = {}
for n = 1, 65 do
  local buf = state.new_session()
  vim.b[buf].straps_last_focus = 1000 + n
  list[n] = buf
end
vim.b[list[65]].straps_last_focus = nil
assert(state.set_session_title(vim.api.nvim_buf_get_name(list[64]), 'a' .. ('é'):rep(150)))
local capped = to_sync()
local mine = 0
for n = 1, 65 do if listed(capped, list[n]) then mine = mine + 1 end end
check(#input(capped).sessions == 64 and mine == 64 and not listed(capped, list[65]), '65 sessions send 64, excluding the least recently focused')
check(listed(capped, list[64]).title == 'a' .. ('é'):rep(127), 'a 301-byte title arrives cut at the UTF-8 boundary below 256 bytes')
finish(capped, sync_output())
finish(to_sync(), sync_output())
settle()
check(noted('64 more recently focused sessions are listed') == 1, 'the cap notifies once')
for _, buf in ipairs(list) do vim.api.nvim_buf_delete(buf, { force = true }) end

local rolled = state.new_session()
local old_path = vim.api.nvim_buf_get_name(rolled)
local rolled_thread = to_sync()
finish(rolled_thread, sync_output())
local rolled_id = vim.b[rolled].straps_messenger_thread_id
vim.api.nvim_buf_set_name(rolled, sessions_dir .. '/successor.straps')
vim.fn.writefile(vim.api.nvim_buf_get_lines(rolled, 0, -1, false), sessions_dir .. '/successor.straps')
local predecessor = state.open_session_file(old_path)
local both = to_sync()
check(listed(both, rolled) and listed(both, predecessor) and vim.b[rolled].straps_messenger_thread_id == rolled_id
  and vim.b[predecessor].straps_messenger_thread_id ~= rolled_id, 'a renamed buffer and its old path opened as a session get distinct IDs')
finish(both, sync_output())
vim.api.nvim_buf_delete(predecessor, { force = true })
vim.cmd('bunload! ' .. rolled)
local fresh = state.open_session_file(old_path)
finish(to_sync(), sync_output())
vim.fn.bufload(rolled)
local reloaded_both = to_sync()
check(vim.b[fresh].straps_messenger_thread_id ~= rolled_id, 'an unloaded rolled-over buffer keeps its ID against a new buffer for its old path')
finish(reloaded_both, sync_output())
local link = dir .. '/link'
vim.uv.fs_symlink(sessions_dir, link)
local linked_name = vim.fs.basename(vim.api.nvim_buf_get_name(a))
vim.api.nvim_buf_delete(a, { force = true })
local via_link = state.open_session_file(link .. '/' .. linked_name)
local linked = to_sync()
check(vim.b[via_link].straps_messenger_thread_id == alpha_thread, 'a thread ID is stable across wipe and reopen through a symlinked directory')
finish(linked, sync_output())
local same, other = session('Shared title'), session('Shared title')
local titles = to_sync()
local left, right = listed(titles, same), listed(titles, other)
check(left.title == 'Shared title' and right.title == left.title and left.thread ~= right.thread,
  'sessions with the same title have distinct threads')
finish(titles, sync_output())
local path = vim.api.nvim_buf_get_name(same)
for _, title in ipairs({ '', ('🔔'):rep(2048) .. 'x', 'bad\nline', 'bad\0nul', 'bad\127', 'bad\255' }) do
  assert(state.set_session_title(path, title))
  local fallback = to_sync()
  check(listed(fallback, same).title == vim.fs.basename(path), 'missing or unusable durable title uses the transcript basename')
  finish(fallback, sync_output())
end
do
  next_call('wait')
  user('StrapsBlocked', { bufnr = same, kind = 'question' })
  finish(next_call('sync'), sync_output())
  setup()
  finish(next_call('inbox'), '[]')
  local kept_blocked = next_call('sync')
  check(listed(kept_blocked, same).status == 'blocked', 'a second setup keeps a blocked session blocked')
  finish(kept_blocked, sync_output())
  next_call('wait')
  user('StrapsUnblocked', { bufnr = same })
  local released = next_call('sync')
  check(listed(released, same).status ~= 'blocked', 'StrapsUnblocked after a second setup ends the blocked status')
  finish(released, sync_output())
  next_call('wait')
  user('StrapsBlocked', { bufnr = same, kind = 'question' })
  finish(next_call('sync'), sync_output())
  setup({ inbound_sessions = false })
  finish(next_call('sync'), vim.json.encode({ status = 'ok', slots = 'unchanged', cut = {} }))
  setup()
  finish(next_call('inbox'), '[]')
  local forgotten = next_call('sync')
  check(listed(forgotten, same).status ~= 'blocked', 'turning inbound_sessions off drops the blocked set, because no unblock event is seen while it is off')
  finish(forgotten, sync_output())
  next_call('wait')
  messenger._timing.refresh_ms = 1000
  vim.wait(1000, function() return false end, 5)
  local rate_start, spawned = vim.uv.hrtime(), {}
  local function pump(target_ms)
    vim.wait(math.max(0, math.ceil(target_ms - (vim.uv.hrtime() - rate_start) / 1e6)), function()
      local p = open('sync')
      if p then
        spawned[#spawned + 1] = p
        finish(p, sync_output())
      end
      return false
    end, 2)
  end
  local at_once
  for n = 0, 29 do
    pump(n * 100)
    user('StrapsStatusChanged', { bufnr = same, status = 'idle' })
    if n == 0 then
      pump(60)
      at_once = #spawned
    end
  end
  pump(3700)
  local shortest = math.huge
  for i = 2, #spawned do shortest = math.min(shortest, (spawned[i].started - spawned[i - 1].started) / 1e6) end
  check(at_once == 1, 'the first refresh runs sync at once')
  check(#spawned == 4, '30 status events at 100 ms spacing cause 4 syncs: one at once and one at the end of each second')
  check(shortest >= 990, 'syncs that refreshes cause start at least one second apart')
  messenger._timing.refresh_ms = 0
end
close_all()
vim.system = real_system
vim.fn.delete(dir, 'rf')
print('MESSENGER_ASSERTIONS=' .. count)
vim.cmd('qa!')
