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
  function p.kill() p.killed, p.done = true, true end
  function p.wait() p.done = true; return { code = 0, signal = 0 } end
  calls[#calls + 1] = p
  return p
end
messenger._timing.retry_ms, messenger._timing.backoff_ms, messenger._timing.fast_ms = 10, 40, -1
messenger._timing.unpaired_ms, messenger._timing.poll_ms = 30, 30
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
    status = 'ok', slot = 'unchanged', cut = {}, deliver = {}, undeliverable = {}, stale_seq = 0, pruned_new = 0, more = false,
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
  local wait = next_call('wait')
  finish(wait, vim.json.encode({ status = 'empty' }))
  return next_call('sync')
end
local function listed(p, buf)
  for _, item in ipairs(input(p).sessions) do
    if item.thread_id == vim.b[buf].straps_messenger_thread_id then return item end
  end
end
local function session(title)
  local buf = state.new_session()
  if title then assert(state.set_session_title(vim.api.nvim_buf_get_name(buf), title)) end
  return buf
end
local function record(n, thread, text, reply_to)
  return { id = ('%032x'):format(n), text = text or ('phone ' .. n), thread_id = thread, reply_to = reply_to }
end
local function inbound_autocmds(event)
  return #vim.api.nvim_get_autocmds({ group = 'straps_messenger.inbound', event = event })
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
check(not listed(first, child), 'a spawned child session is not listed')
check(listed(first, peer) and listed(first, peer).title == untitled_name, 'an untitled session is listed under its transcript basename')
local real = vim.uv.fs_realpath(vim.api.nvim_buf_get_name(a))
check(vim.b[a].straps_messenger_thread_id == vim.fn.sha256('straps-messenger thread\0' .. real):sub(1, 32),
  'a file-backed thread ID is the hash of its real transcript path')
finish(first, sync_output())
local wait = next_call('wait')
finish(wait, vim.json.encode({ status = 'empty' }))
local after_empty = next_call('sync')
check(follows(wait, after_empty), 'an empty wait result is followed by sync')
assert(state.set_session_title(vim.api.nvim_buf_get_name(a), 'Alpha renamed'))
finish(after_empty, sync_output())
wait = next_call('wait')
finish(wait, vim.json.encode({ status = 'ready' }))
local receive = next_call('receive')
finish(receive, vim.json.encode({ record(90, nil, 'v1 quiet') }))
local after_receive = next_call('sync')
settle()
check(noted('new message(s)') == 0, 'with watch off, a receive shows no new-message notice')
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
finish(steer, sync_output({ deliver = { record(3, alpha_thread, 'phone steer') } }))
settle()
local queue = vim.b[a].straps_steering
check(type(queue) == 'table' and queue[#queue].text == 'phone steer' and queue[#queue].phone == true, 'a running session is steered with a phone entry')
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
finish(threadless, sync_output({ deliver = { record(14, nil, 'no thread') } }))
settle()
check(noted('Skipped invalid helper messages') == skipped + 1 and provenance.get(a).latest ~= 'no thread', 'a delivered record without thread_id is skipped')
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
check(noted('Phone message for an unknown session not delivered') == 1, 'an undeliverable record without thread_id names an unknown session')

local slot = to_sync()
finish(slot, sync_output({ slot = 'unsupported' }))
settle()
check(messenger.status() == 'relay_unsupported', 'slot unsupported sets relay_unsupported')
finish(to_sync(), sync_output({ slot = 'unsupported' }))
settle()
check(noted('does not support session lists') == 1, 'relay_unsupported notifies once')
finish(to_sync(), sync_output({ slot = 'failed', slot_error = 'relay returned 500' }))
finish(to_sync(), sync_output({ slot = 'retrying' }))
finish(to_sync(), sync_output({ slot = 'failed', slot_error = 'relay returned 500' }))
settle()
check(messenger.status() == 'retrying' and noted('relay returned 500') == 1, 'slot failures set retrying and notify once per distinct error')
finish(to_sync(), sync_output({ slot = 'sent' }))
settle()
check(messenger.status() == 'running', 'a sent slot clears retrying')
finish(to_sync(), sync_output({ cut = { alpha_thread } }))
finish(to_sync(), sync_output({ cut = { alpha_thread } }))
settle()
check(noted('other Neovims hold the first 64: Alpha renamed') == 1, 'cut notifies once per change')
finish(to_sync(), sync_output({ stale_seq = 2, pruned_new = 3 }))
settle()
check(noted('2 phone message(s) dropped as repeats') == 1 and noted('3 unread phone message(s) were pruned') == 1,
  'stale_seq and pruned_new notify')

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
for _, item in ipairs(input(after_wipe).sessions) do if item.thread_id == wiped_thread then still = true end end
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
  if item.thread_id == dup_thread then copies = copies + 1 end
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
check(#calls == before_leave + 1 and input(leave).leave == true and #input(leave).sessions == 0 and leave.argv[3] == helper_state,
  'turning the option off runs a leave with the previous settings after the in-flight sync')
finish(leave, vim.json.encode({ status = 'ok', slot = 'unchanged', cut = {} }))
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
finish(overlap_leave, vim.json.encode({ status = 'ok', slot = 'unchanged', cut = {} }))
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
finish(helper_moved, vim.json.encode({ status = 'ok', slot = 'unchanged', cut = {} }))
check(next_call('inbox').argv[1] == helper .. '-new', 'the new setup watches with the new helper')
setup({ inbound_sessions = false })
finish(next_call('sync'), vim.json.encode({ status = 'ok', slot = 'unchanged', cut = {} }))
close_all()

package.loaded.straps_messenger = nil
local reloaded = require('straps_messenger')
reloaded._timing.retry_ms, reloaded._timing.fast_ms = 10, -1
reloaded.setup({ helper = helper, state = helper_state, inbound_sessions = true })
finish(next_call('inbox'), '[]')
local reloaded_sync = next_call('sync')
check(reloaded ~= messenger and input(reloaded_sync).instance == instance, 'the instance ID survives a module reload')
finish(reloaded_sync, sync_output())
reloaded.setup({ helper = helper, state = helper_state, inbound_sessions = false })
finish(next_call('sync'), vim.json.encode({ status = 'ok', slot = 'unchanged', cut = {} }))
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
finish(moved, vim.json.encode({ status = 'ok', slot = 'unchanged', cut = {} }))
local moved_inbox = next_call('inbox')
check(moved_inbox.argv[3] == other_state, 'the new setup watches the new state path')
setup({ inbound_sessions = false })
finish(next_call('sync'), vim.json.encode({ status = 'ok', slot = 'unchanged', cut = {} }))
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
finish(next_call('sync'), sync_output())
local leaving = #calls
vim.api.nvim_exec_autocmds('VimLeavePre', { group = 'straps_messenger.inbound' })
check(#calls == leaving + 1 and calls[#calls].command == 'sync' and input(calls[#calls]).leave == true, 'VimLeavePre runs a leave')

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
local old = next_call('sync')
finish(old, 'straps-message-client: unknown command', 1)
settle()
check(messenger.status() == 'helper_too_old' and noted('need a straps-message-client with the sync command') == 1, 'helper_too_old notifies')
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
check(noted('2 new message(s)') == 1, 'the notice counts only records without thread_id')

setup({ watch = true })
finish(next_call('inbox'), vim.json.encode({ record(30, nil) }))
finish(next_call('sync'), sync_output())
finish(next_call('wait'), vim.json.encode({ status = 'ready' }))
local page = {}
for n = 50, 35, -1 do page[#page + 1] = record(n, alpha_thread) end
finish(next_call('receive'), vim.json.encode(page))
finish(next_call('sync'), sync_output())
settle()
check(noted('new message(s)') == 1, 'a full page of session messages shows no notice')
finish(next_call('wait'), vim.json.encode({ status = 'ready' }))
local mixed = {}
for n = 80, 65, -1 do mixed[#mixed + 1] = record(n, n % 2 == 0 and alpha_thread or nil) end
finish(next_call('receive'), vim.json.encode(mixed))
finish(next_call('sync'), sync_output())
settle()
check(noted('8+ new message(s)') == 1, 'a full mixed page counts records without thread_id and marks the page full')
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
finish(next_call('sync'), sync_output())
settle()
check(messenger.status() == 'watch_unsupported', 'poll mode keeps watch_unsupported after recovering from errors')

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
a = via_link

registry.define({ name = 'fn.provider', kind = 'fn', source = 'return function(_, ctx) return _G.ask_provider(ctx) end' })
setup({ agent_messages = true })
finish(next_call('inbox'), '[]')
finish(next_call('sync'), sync_output())
local mid = ('a'):rep(32)
local ask_result
_G.ask_provider = function(ctx)
  ask_result = { pcall(registry.call, 'tool.ask_app', { question = 'Which?', context = 'ctx' }, ctx) }
  return { stop_reason = 'end_turn', content = { { type = 'text', text = 'done' } } }
end
local asker = state.new_session()
state.append_text(asker, 'ask')
local receives = count_of('receive')
loop.start(asker)
finish(next_call('send-tracked'), vim.json.encode({ status = 'sent', id = mid }))
finish(next_call('reply'), 'null')
local waiting_sync = to_sync()
check(vim.deep_equal(input(waiting_sync).waiting, { mid }), 'sync carries the waiting question ID')
check(count_of('receive') == receives, 'ask_app in waiter mode runs no receive of its own')
finish(waiting_sync, sync_output())
finish(next_call('wait'), vim.json.encode({ status = 'empty' }))
local answer = record(60, vim.b[asker].straps_messenger_thread_id, 'answer', mid)
finish(next_call('reply'), vim.json.encode(answer))
wait_for(function() return ask_result ~= nil end, 'ask result')
check(ask_result[1] and vim.deep_equal(vim.json.decode(ask_result[2]), answer), 'a v4 reply with thread_id passes lookup after a wait wakes the waiter')
finish(next_call('sync'), sync_output())
local after_ask = to_sync()
check(#input(after_ask).waiting == 0, 'a finished ask leaves waiting')
finish(after_ask, sync_output())
ask_result = nil
local raced = state.new_session()
state.append_text(raced, 'ask')
loop.start(raced)
local rid = ('f'):rep(32)
finish(next_call('send-tracked'), vim.json.encode({ status = 'sent', id = rid }))
local held_reply = next_call('reply')
finish(next_call('wait'), vim.json.encode({ status = 'ready' }))
finish(next_call('receive'), '[]')
finish(next_call('sync'), sync_output())
finish(held_reply, 'null')
local raced_answer = record(63, vim.b[raced].straps_messenger_thread_id, 'raced answer', rid)
local second_reply
local looked_again = vim.wait(1000, function()
  for _, p in ipairs(calls) do if p.command == 'reply' and not p.done and p ~= held_reply then second_reply = p end end
  return second_reply ~= nil
end, 2)
check(looked_again, 'a wake during the lookup makes ask_app look again before the next wait result')
finish(second_reply, vim.json.encode(raced_answer))
wait_for(function() return ask_result ~= nil end, 'raced ask')
check(ask_result[1] and vim.json.decode(ask_result[2]).text == 'raced answer', 'the raced ask returns its answer')
ask_result = nil
local polled_ask = state.new_session()
state.append_text(polled_ask, 'ask')
loop.start(polled_ask)
local did = ('d'):rep(32)
finish(next_call('send-tracked'), vim.json.encode({ status = 'sent', id = did }))
finish(next_call('reply'), 'null')
local live_wait
wait_for(function()
  for i = #calls, 1, -1 do
    if calls[i].command == 'wait' and not calls[i].done then live_wait = calls[i]; return true end
  end
end, 'live wait')
finish(live_wait, 'straps-message-client: unknown command', 1)
settle()
local held_sync
wait_for(function()
  for _, p in ipairs(vim.list_slice(calls)) do
    if not p.done then
      if p.command == 'sync' then
        if vim.tbl_contains(input(p).waiting, did) then held_sync = true end
        finish(p, sync_output())
      elseif p.command == 'reply' then
        finish(p, held_sync and vim.json.encode(record(62, nil, 'v1 on', did)) or 'null')
      elseif p.command == 'receive' then
        finish(p, '[]')
      elseif p.command == 'wait' and vim.uv.hrtime() - p.started > 20e6 then
        finish(p, vim.json.encode({ status = 'empty' }))
      end
    end
  end
  return ask_result ~= nil
end, 'ask after watch became unsupported')
check(messenger.status() == 'watch_unsupported' and held_sync == true, 'with the watch unsupported during an ask, sync still carries its question ID')
check(ask_result[1] and vim.json.decode(ask_result[2]).text == 'v1 on', 'a v1 reply completes the ask with the feature on')
setup({ agent_messages = true })
finish(next_call('inbox'), '[]')
finish(next_call('sync'), sync_output())
ask_result = nil
local cancelled = state.new_session()
state.append_text(cancelled, 'ask')
loop.start(cancelled)
finish(next_call('send-tracked'), vim.json.encode({ status = 'sent', id = ('b'):rep(32) }))
finish(next_call('reply'), 'null')
settle()
loop.stop(cancelled)
wait_for(function() return ask_result ~= nil end, 'cancelled ask')
local after_cancel = to_sync()
check(not ask_result[1] and #input(after_cancel).waiting == 0, 'a cancelled ask leaves waiting')
finish(after_cancel, sync_output())
ask_result = nil
local fallback = state.new_session()
state.append_text(fallback, 'ask')
loop.start(fallback)
finish(next_call('send-tracked'), vim.json.encode({ status = 'sent', id = ('c'):rep(32) }))
finish(next_call('reply'), 'null')
settle()
setup({ agent_messages = true, inbound_sessions = false })
finish(next_call('reply'), 'null')
local fallback_reply = calls[#calls]
local own = next_call('receive')
check(fallback_reply.command == 'reply' and follows(fallback_reply, own), 'a second setup during an ask falls back to the ask_app receive loop')
finish(own, '[]')
finish(next_call('reply'), vim.json.encode(record(61, nil, 'v1 answer', ('c'):rep(32))))
wait_for(function() return ask_result ~= nil end, 'fallback ask')
check(ask_result[1] and vim.json.decode(ask_result[2]).text == 'v1 answer', 'a v1 reply reaches ask_app after the fallback')

close_all()

local function check_questions()
  local function newest_open(command, id)
    local found
    wait_for(function()
      for _, p in ipairs(calls) do if p.command == command and not p.done and (not id or p.argv[5] == id) then found = p end end
      return found ~= nil
    end, command .. ' ' .. (id or ''))
    return found
  end
  local results = {}
  _G.ask_provider = function(ctx)
    if not results[ctx.bufnr] then
      results[ctx.bufnr] = { pcall(registry.call, 'tool.ask_app', { question = 'Which?', context = 'ctx' }, ctx) }
    end
    return { stop_reason = 'end_turn', content = { { type = 'text', text = 'done' } } }
  end
  local function asked(id)
    local buf = state.new_session()
    state.append_text(buf, 'ask')
    loop.start(buf)
    finish(next_call('send-tracked'), vim.json.encode({ status = 'sent', id = id }))
    local lookup = newest_open('reply', id)
    return buf, lookup
  end
  local function question_id(digit) return ('c'):rep(31) .. digit end
  local function transcript(buf) return table.concat(vim.api.nvim_buf_get_lines(buf, 0, -1, false), '\n') end
  local function occurrences(buf, text) return select(2, transcript(buf):gsub(vim.pesc(text), '')) end
  local function queued(buf) return #(vim.b[buf].straps_steering or {}) end
  local function answer_lookups()
    for _, p in ipairs(vim.list_slice(calls)) do
      if p.command == 'reply' and not p.done then finish(p, 'null') end
    end
  end
  local function result_of(buf, what)
    wait_for(function() answer_lookups(); return results[buf] ~= nil end, what)
    return results[buf]
  end
  local function delivers(...)
    finish(to_sync(), sync_output({ deliver = { ... } }))
    settle()
  end
  local function thread_of(buf) return vim.b[buf].straps_messenger_thread_id end

  setup({ agent_messages = true })
  finish(next_call('inbox'), '[]')
  finish(next_call('sync'), sync_output())
  local left, left_lookup = asked(question_id('1'))
  finish(left_lookup, 'null')
  local right, right_lookup = asked(question_id('2'))
  finish(right_lookup, 'null')
  local bystander = state.new_session()
  local unquoted = record(70, thread_of(left), 'unquoted for left')
  delivers(unquoted)
  local left_result = result_of(left, 'unquoted result')
  check(left_result[1], 'an unquoted message ends the ask in its session')
  local decoded = vim.json.decode(left_result[2])
  check(decoded.text == 'unquoted for left' and decoded.id == unquoted.id, 'the result holds the unquoted message')
  check(decoded.reply_to == nil and type(decoded.note) == 'string' and decoded.note:find('without quoting the question', 1, true), 'the result says that the message does not quote the question')
  wait_for(function() return not loop.running(left) end, 'left run end')
  check(occurrences(left, 'unquoted for left') == 0 and queued(left) == 0, 'the returned message does not also enter the session')
  check(results[right] == nil and loop.running(right), 'an unquoted message leaves the question of another session waiting')
  answer_lookups()
  local left_sync = to_sync()
  check(vim.deep_equal(input(left_sync).waiting, { question_id('2') }), 'only the answered question leaves the waiting list')
  finish(left_sync, sync_output())
  _G.inbound_hold = false
  delivers(record(71, thread_of(bystander) or vim.fn.sha256('straps-messenger thread\0' .. vim.uv.fs_realpath(vim.api.nvim_buf_get_name(bystander))):sub(1, 32), 'for the bystander'))
  wait_for(function() return results[bystander] ~= nil or loop.running(bystander) end, 'bystander run')
  check(provenance.get(bystander).latest == 'for the bystander' and results[right] == nil, 'a message to a session that is not waiting starts that session')
  loop.stop(bystander)
  wait_for(function() answer_lookups(); return not loop.running(bystander) end, 'bystander stop')
  delivers(record(72, thread_of(right), 'about another message', question_id('9')))
  check(results[right] == nil and queued(right) == 1, 'a message that quotes another message steers the waiting session')
  delivers(record(73, thread_of(right), 'late quoted answer', question_id('2')))
  local quoted = vim.json.decode(result_of(right, 'quoted result')[2])
  check(quoted.text == 'late quoted answer', 'a delivered message that quotes the waiting question ends the ask')
  check(quoted.note == nil, 'a result that quotes the question has no note')
  wait_for(function() return not loop.running(right) end, 'right run end')
  check(occurrences(right, 'late quoted answer') == 0, 'a delivered quoted answer does not also enter the session')
  check(occurrences(right, 'about another message') == 1, 'a message that quotes another message enters the session once')

  local overlapping, overlapping_lookup = asked(question_id('3'))
  delivers(record(74, thread_of(overlapping), 'unquoted during lookup'))
  finish(overlapping_lookup, vim.json.encode(record(75, thread_of(overlapping), 'quoted during lookup', question_id('3'))))
  wait_for(function() return results[overlapping] ~= nil end, 'overlapping result')
  check(vim.json.decode(results[overlapping][2]).text == 'quoted during lookup', 'a quoted reply already read by the lookup is the result')
  wait_for(function() return not loop.running(overlapping) and occurrences(overlapping, 'unquoted during lookup') > 0 end, 'unquoted message after lookup')
  check(occurrences(overlapping, 'unquoted during lookup') == 1, 'the unquoted message that lost to a quoted reply enters the session once')

  local stopped, stopped_lookup = asked(question_id('4'))
  finish(stopped_lookup, 'null')
  settle()
  local handing_out = to_sync()
  handing_out.done = true
  handing_out.opts.stdout(nil, sync_output({ deliver = { record(76, thread_of(stopped), 'unquoted before stop') } }))
  handing_out.exit({ code = 0, signal = 0 })
  vim.schedule(function() loop.stop(stopped) end)
  wait_for(function() return results[stopped] ~= nil end, 'stopped ask')
  check(not results[stopped][1], 'a stop after the message arrived still cancels the ask')
  wait_for(function() return occurrences(stopped, 'unquoted before stop') + queued(stopped) > 0 end, 'message after the stop')
  wait_for(function() return not loop.running(stopped) end, 'stopped run end')
  settle()
  check(occurrences(stopped, 'unquoted before stop') + queued(stopped) == 1, 'a message that arrived just before the stop reaches the session once')

  local pair_results = {}
  local pair_done = false
  local question_names = { 'older', 'middle', 'newer' }
  _G.ask_provider = function(ctx)
    if not pair_done then
      local function body(name)
        return function(child)
          pair_results[name] = registry.call('tool.ask_app', { question = name, context = 'ctx' }, child)
          return 'finished'
        end
      end
      ctx.run_parallel(vim.tbl_map(body, question_names))
      pair_done = true
    end
    return { stop_reason = 'end_turn', content = { { type = 'text', text = 'done' } } }
  end
  local double = state.new_session()
  state.append_text(double, 'ask twice')
  loop.start(double)
  local function accept(name, id)
    local found
    wait_for(function()
      for _, p in ipairs(calls) do
        if p.command == 'send-tracked' and not p.done and vim.startswith(input(p).text, name) then found = p end
      end
      return found
    end, name)
    finish(found, vim.json.encode({ status = 'sent', id = id }))
    finish(newest_open('reply', id), 'null')
  end
  accept('older', question_id('5'))
  accept('middle', question_id('b'))
  accept('newer', question_id('6'))
  local real_pairs = pairs
  local function walk_questions(...)
    local order = vim.tbl_map(question_id, { ... })
    pairs = function(t)
      local held = {}
      for _, id in ipairs(order) do if t[id] ~= nil then held[#held + 1] = id end end
      if #held < 2 then return real_pairs(t) end
      local i = 0
      return function()
        i = i + 1
        if held[i] then return held[i], t[held[i]] end
      end
    end
  end
  walk_questions('5', 'b', '6')
  delivers(record(77, thread_of(double), 'first unquoted'))
  wait_for(function() answer_lookups(); return next(pair_results) ~= nil end, 'first of three results')
  check(pair_results.newer and vim.json.decode(pair_results.newer).text == 'first unquoted', 'the newest of three questions in one session gets the unquoted message')
  settle()
  check(pair_results.older == nil and pair_results.middle == nil and queued(double) == 0, 'the older questions keep waiting and nothing steers the session')
  walk_questions('b', '5')
  delivers(record(80, thread_of(double), 'middle unquoted'))
  wait_for(function() answer_lookups(); return pair_results.middle or pair_results.older end, 'second of three results')
  pairs = real_pairs
  check(pair_results.middle and vim.json.decode(pair_results.middle).text == 'middle unquoted', 'the newest question wins when it is walked first')
  delivers(record(78, thread_of(double), 'second unquoted'), record(79, thread_of(double), 'third unquoted'))
  wait_for(function() answer_lookups(); return pair_done end, 'all results')
  check(vim.json.decode(pair_results.older).text == 'second unquoted', 'the next unquoted message answers the oldest question')
  wait_for(function() return not loop.running(double) end, 'double run end')
  check(occurrences(double, 'third unquoted') == 1 and occurrences(double, 'second unquoted') == 0 and occurrences(double, 'first unquoted') == 0,
    'a message beyond the waiting questions enters the session once')

  pair_done, pair_results, question_names = false, {}, { 'older', 'newer' }
  local abandoned = state.new_session()
  state.append_text(abandoned, 'ask twice')
  loop.start(abandoned)
  accept('older', question_id('7'))
  accept('newer', question_id('8'))
  settle()
  local before_abandon = to_sync()
  before_abandon.done = true
  before_abandon.opts.stdout(nil, sync_output({ deliver = { record(81, thread_of(abandoned), 'unquoted before parallel stop') } }))
  before_abandon.exit({ code = 0, signal = 0 })
  vim.schedule(function() loop.stop(abandoned) end)
  wait_for(function() return occurrences(abandoned, 'unquoted before parallel stop') + queued(abandoned) > 0 end, 'message after the parallel stop')
  wait_for(function() return not loop.running(abandoned) end, 'parallel stop run end')
  settle()
  check(next(pair_results) == nil and occurrences(abandoned, 'unquoted before parallel stop') + queued(abandoned) == 1,
    'a stop of parallel questions sends an unreturned message to the session once')
  local after_abandon = to_sync()
  check(#input(after_abandon).waiting == 0, 'stopped parallel questions leave the waiting list')
  finish(after_abandon, sync_output())

  messenger._timing.retry_ms = 10
  results = {}
  _G.ask_provider = function(ctx)
    if not results[ctx.bufnr] then
      results[ctx.bufnr] = { pcall(registry.call, 'tool.ask_app', { question = 'Which?', context = 'ctx' }, ctx) }
    end
    return { stop_reason = 'end_turn', content = { { type = 'text', text = 'done' } } }
  end
  local offline, offline_lookup = asked(question_id('a'))
  finish(offline_lookup, 'null')
  local sends_before = count_of('send-tracked')
  for _ = 1, 3 do
    finish(next_call('wait'), 'relay down', 7)
    finish(next_call('sync'), sync_output({ slot = 'failed', slot_error = 'relay down' }))
    settle()
    answer_lookups()
  end
  check(messenger.status() == 'retrying', 'the watch is retrying before the ask makes its own receive')
  messenger._timing.retry_ms = 60000
  local own_receive
  wait_for(function()
    answer_lookups()
    own_receive = open('receive')
    return own_receive ~= nil
  end, 'ask receive during the outage')
  local offline_notices = noted('relay error, still waiting')
  finish(own_receive, 'relay down', 7)
  wait_for(function() answer_lookups(); return noted('relay error, still waiting') == offline_notices + 1 end, 'retry notice')
  check(loop.running(offline) and results[offline] == nil, 'the ask keeps waiting while the relay is down')
  local recovered_notices = noted('relay back, still waiting')
  finish(newest_open('wait'), vim.json.encode({ status = 'empty' }))
  wait_for(function() answer_lookups(); return noted('relay back, still waiting') == recovered_notices + 1 end, 'recovery notice')
  check(noted('relay back, still waiting') == recovered_notices + 1 and open('receive') == nil, 'a watch that recovers ends the retry pause of the ask')
  finish(newest_open('sync'), sync_output({ deliver = { record(82, thread_of(offline), 'unquoted after outage') } }))
  check(vim.json.decode(result_of(offline, 'result after outage')[2]).text == 'unquoted after outage', 'an unquoted message ends the ask after an outage')
  check(count_of('send-tracked') == sends_before, 'an outage with the watch running sends no question again')
end
check_questions()

close_all()
vim.system = real_system
vim.fn.delete(dir, 'rf')
print('MESSENGER_ASSERTIONS=' .. count)
vim.cmd('qa!')
