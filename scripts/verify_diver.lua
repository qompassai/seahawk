-- Reference-client check: Diver's native Lua MCP client (lua/ai/mcp/client.lua)
-- drives blender-gate against a live add-on. Diver's own registry is never
-- touched: the registry is pointed at a scratch data dir first.
--
--   nvim --clean --headless -l scripts/verify_diver.lua \
--     <diver repo> <blender-gate bin> <endpoint.json> <scratch dir> <out.json>
--
-- Exit 0 only if every check passes; the record is written to <out.json>.

local diver, bin, endpoint, scratch, out = arg[1], arg[2], arg[3], arg[4], arg[5]
assert(diver and bin and endpoint and scratch and out, 'usage: <diver> <bin> <endpoint> <scratch> <out>')
package.path = diver .. '/lua/?.lua;' .. diver .. '/lua/?/init.lua;' .. package.path

local registry = require('ai.mcp.registry')
registry._test_set_data_dir(scratch)
local added, add_err = registry.add({
    name = 'blender-gate',
    command = bin,
    args = { 'serve', '--endpoint', endpoint, '--policy', scratch .. '/no-policy.json', '--audit', scratch .. '/audit.jsonl' },
    enabled = true,
})
assert(added, 'registry.add: ' .. tostring(add_err))

local client = require('ai.mcp.client')
local record = { client = 'diver ai.mcp.client', checks = {} }
local failures = 0

local function check(name, ok, detail)
    record.checks[#record.checks + 1] = { name = name, ok = ok, detail = detail }
    if not ok then
        failures = failures + 1
    end
    io.stdout:write(('%s %s %s\n'):format(ok and 'PASS' or 'FAIL', name, detail or ''))
end

local started, start_err = false, nil
client.start('blender-gate', function(err)
    start_err = err
    started = true
end)
vim.wait(20000, function()
    return started
end, 50)
check('start (server/discover, modern era)', started and start_err == nil, tostring(start_err))

local function call(method, params)
    local done, result, err = false, nil, nil
    client.request('blender-gate', method, params, function(e, r)
        err, result, done = e, r, true
    end, 60000)
    vim.wait(65000, function()
        return done
    end, 50)
    return err, result
end

local function tool(name, args)
    local err, result = call('tools/call', { name = name, arguments = args or vim.empty_dict() })
    if err ~= nil or result == nil then
        return nil, tostring(err)
    end
    if result.isError then
        return nil, result.content and result.content[1] and result.content[1].text or 'isError'
    end
    return result.structuredContent, nil
end

if started and start_err == nil then
    local err, listed = call('tools/list', vim.empty_dict())
    local count = listed and listed.tools and #listed.tools or 0
    check('tools/list', err == nil and count == 20, ('%d tools %s'):format(count, tostring(err)))

    local status, serr = tool('bridge_status')
    check('bridge_status', status ~= nil and status.background == true, serr or ('blender ' .. tostring(status.blender_version)))

    local hero, herr = tool('object_summary', { name = 'Hero' })
    check('object_summary Hero', hero ~= nil and hero.mesh ~= nil and hero.mesh.faces == 6, herr)

    local session, oerr = tool('session_open', { owner = 'diver', origin_lane = 'general', content_label = 'sfw' })
    check('session_open', session ~= nil and type(session.session_id) == 'string', oerr)
    if session ~= nil then
        local lock, lerr = tool('lock_acquire', { session_id = session.session_id })
        check('lock_acquire', lock ~= nil and lock.you_hold == true, lerr)
        local plan, perr = tool('execute_code', { session_id = session.session_id, code = 'x = 1' })
        check('execute_code default-deny (no policy)', plan ~= nil and plan.decision.code == 'policy_denied', perr)
        local closed, cerr = tool('session_close', { session_id = session.session_id })
        check('session_close', closed ~= nil, cerr)
    end
    local _, nerr = tool('object_summary', { name = 'Nobody' })
    check('typed refusal surfaces', nerr ~= nil and nerr:match('^not_found:') ~= nil, nerr)
end

client.stop_all()
record.failures = failures
local fh = assert(io.open(out, 'w'))
fh:write(vim.json.encode(record))
fh:close()
os.exit(failures == 0 and started and 0 or 1)
