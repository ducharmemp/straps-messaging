local root = vim.fn.fnamemodify(debug.getinfo(1, 'S').source:sub(2), ':p:h:h:h')
vim.opt.rtp:prepend(root)
vim.opt.rtp:prepend(vim.env.STRAPS_ROOT or (root .. '/../straps'))
local count = 0
local function check(value, message)
  count = count + 1
  if count == tonumber(vim.env.MESSENGER_INVERT) then value = not value end
  assert(value, 'assertion ' .. count .. ': ' .. message)
end
local dir = vim.fn.tempname()
vim.fn.mkdir(dir, 'p')
vim.fn.writefile({ '{}' }, dir .. '/state.json')
local child = vim.api.nvim_create_buf(false, true)
local parent = vim.api.nvim_get_current_buf()
vim.b[child].straps_parent = parent
vim.b[child].straps_session, vim.b[parent].straps_session = true, true
local adapter, calls = nil, {}
package.loaded['straps.relay'] = { set = function(value) adapter = value end }
vim.system = function(argv, opts, cb)
  local job = { command = argv[4], body = opts.stdin, wait = function() end }
  function job.finish(data)
    opts.stdout(nil, vim.json.encode(data))
    cb({ code = 0, signal = 0 })
  end
  function job.kill() cb({ code = 0, signal = 9 }) end
  calls[#calls + 1] = job
  return job
end
local function take(command)
  local found
  assert(vim.wait(1000, function()
    for i, job in ipairs(calls) do
      if job.command == command then found = table.remove(calls, i); return true end
    end
  end, 2), command)
  return found
end
local messenger = require('straps_messenger')
messenger.setup({ session_sync = true, state = dir })
take('inbox').finish({})
local sync = take('sync')
local body = vim.json.decode(sync.body)
check(body.mirror and #body.sessions == 2, 'register unnamed parent and child')
local thread = vim.b[child].straps_messenger_thread_id
check(thread and thread ~= vim.b[parent].straps_messenger_thread_id, 'distinct live addresses')
local answers = {}
local function answer(i, text) answers[#answers + 1] = i or text; return true end
local original = adapter
local spec = { kind = 'permission', text = string.rep('π\\"', 5500), choices = { 'No', 'Yes' } }
local close = adapter.prompt(child, spec, answer)
messenger.setup({ session_sync = true, state = dir, watch = true })
check(original == adapter, 'keep pending questions across watch changes')
check(#calls == 0, 'wait for registration')
local function synced(job, records) job.finish({ status = 'ok', slot = 'sent', deliver = records or {} }) end
synced(sync)
take('retry-mirror').finish({ status = 'sent', pending = 0 })
local function event()
  local data, last, id, valid = {}, nil, nil, true
  repeat
    local job = take('send-mirror')
    local payload = vim.json.decode(job.body)
    local part = vim.json.decode(payload.text:sub(10))
    valid = valid and vim.startswith(payload.text, 'STRAPS/1 ') and #payload.text <= 8192 and part.part == #data + 1
      and payload.thread_id == thread and (not id or id == part.id)
    id, last = part.id, part.total
    data[#data + 1] = part.data
    job.finish({ status = 'sent', id = string.rep('a', 32) })
  until #data == last
  check(valid, 'ordered UTF-8 fragments on one thread')
  return vim.json.decode(table.concat(data))
end
local review = event()
check(review.text == spec.text and review.choices[2] == 'Yes', 'full review and choices')
local function reply(data, buf, id)
  return { text = 'STRAPS-ANSWER/1 ' .. vim.json.encode(data), thread_id = vim.b[buf or child].straps_messenger_thread_id,
    id = string.rep('b', 32), reply_to = id or review.request }
end
local chat = 0
require('straps.steering').deliver = function() chat = chat + 1 end
synced(take('sync'), { reply({ index = 1 }, parent), reply({ index = 3 }), reply({ text = 'Yes' }), reply({ index = 2 }),
  reply({ index = 1 }), { text = 'Yes', id = string.rep('d', 32), thread_id = thread } })
take('wait')
check(#answers == 1 and answers[1] == 2, 'only first matching choice wins')
check(chat == 1, 'only ordinary text enters chat')
close('Yes')
local resolved = event()
check(resolved.kind == 'closed' and resolved.request == review.request, 'close same request')
local dismiss = adapter.prompt(child, { kind = 'question', text = 'Which?', free = true }, answer)
local question = event()
dismiss('dismissed')
check(event().request == question.request, 'local dismissal')
check(adapter.receive(child, reply({ text = 'late' }, child, question.request)) and #answers == 1, 'discard late reply')
adapter.message(child, 'assistant', 'done')
check(event().text == 'done', 'assistant text')
local finish = adapter.prompt(child, { kind = 'question', text = 'Where?', free = true }, answer)
local free = event()
adapter.receive(child, reply({ text = 'here' }, child, free.request))
check(answers[2] == 'here', 'accept free text')
finish('here')
check(event().request == free.request, 'close answered question')
messenger.setup({ state = dir })
check(adapter == nil, 'disconnect on disable')
vim.fn.delete(dir, 'rf')
print('MESSENGER_ASSERTIONS=' .. count)
