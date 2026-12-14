-- Run by e2e_local_cache.rs in a throwaway Neovim process.
local root, old, current = unpack(arg)
local function normalized(path)
        return (path:gsub('\\', '/'):gsub('^//%?/UNC/', '//'):gsub('^//%?/', ''))
end
root = normalized(root)
local entry = root .. '/init.lua'
local old_entry = root .. '/generations/' .. old .. '/init.lua'
package.path = root:match('^(.*)/rsplug$') .. '/?.lua;' .. package.path

-- Only leave standard C searchers; the Neovim runtimepath searcher uses vim.
local editor, loaders, dbg, files = vim, package.loaders, debug, io
local plain = {}
for _, f in ipairs(loaders) do
	if dbg.getinfo(f, 'S').what == 'C' then table.insert(plain, f) end
end
local function sandbox(name, expected)
	editor.env.RSPLUG_GENERATION = name
	package.loaded['rsplug.init'] = nil
	package.loaders, vim, debug, io = plain, nil, nil, nil
	local m = require('rsplug.init')
	if name == 'retained' then
		assert(require('rsplug.generations.' .. current .. '.init').id == current)
	end
	package.loaders, vim, debug, io = loaders, editor, dbg, files
	assert(m.id == expected and normalized(m.root) == root and normalized(m.dir) == root .. '/generations/' .. expected, name)
	assert(not package.loaded['_rsplug/generation'])
end
sandbox(nil, current)
sandbox('', current)
sandbox('../x', current)
sandbox(('f'):rep(32), current)
sandbox('retained', old)
sandbox(old, old)

vim.env.RSPLUG_GENERATION = nil
vim.o.loadplugins = false
assert(dofile(old_entry).id == old and not vim.g.rsplug_loaded)
vim.o.loadplugins = true
vim.env.RSPLUG_GENERATION = 'retained'
local running = dofile(entry)
assert(running.id == old and running == package.loaded['_rsplug/generation'])
assert(dofile(old_entry).id == old)
local warnings = {}
vim.notify = function(msg, level) if level == vim.log.levels.WARN then table.insert(warnings, msg) end end
assert(dofile(root .. '/generations/' .. current .. '/init.lua').id == current and #warnings == 1)
vim.env.RSPLUG_GENERATION = nil
package.loaded['rsplug.init'] = nil
assert(require('rsplug.init').id == current and #warnings == 2)
assert(package.loaded['_rsplug/generation'] == running)
local seen = false
local watcher = require('rsplug').watch(function(latest, active)
	seen = latest == current and active == old
end)
assert(vim.wait(1500, function() return seen end, 10), 'watch did not observe the default link')
watcher.stop()
