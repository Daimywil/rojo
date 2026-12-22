--[[
	Creates a function that writes the source of a script and makes sure that it
	arrives.

	Studio takes a moment to write a source, and it can fail, for example when
	the script is being edited at that moment. Whoever asked for it is long gone
	by then, so a failed write has to be tried again here, or the script keeps
	its old source while everything else believes that it has the new one.

	Writes to one script never overlap, since they could finish in another
	order. Of the sources that come in during a write, only the last matters.
]]

local Packages = script.Parent.Parent.Packages
local Log = require(Packages.Log)

local RETRY_DELAYS = { 0.1, 0.5, 2 }

export type Options = {
	-- Writes a source, and errors if that fails. May yield.
	write: (instance: LuaSourceContainer, source: string) -> (),

	-- Another way to write, for when the first keeps failing.
	writeDirectly: (instance: LuaSourceContainer, source: string) -> (),
	wait: ((duration: number) -> ())?,
}

local function createSourceWriter(options: Options)
	local wait = options.wait or task.wait

	-- The source that each script should get next, and the scripts that are
	-- being written to.
	local pending: { [LuaSourceContainer]: string } = {}
	local writing: { [LuaSourceContainer]: boolean } = {}

	local function writeUntilItWorks(instance, source)
		local success, err = pcall(options.write, instance, source)

		for _, delay in RETRY_DELAYS do
			if success then
				return
			end

			Log.debug("Could not write the source of {}, trying again: {}", instance:GetFullName(), err)
			wait(delay)

			if pending[instance] ~= nil then
				-- There is a newer source, so this one doesn't matter anymore.
				return
			end

			success, err = pcall(options.write, instance, source)
		end

		if not success then
			success = pcall(options.writeDirectly, instance, source)
		end

		if not success then
			Log.warn(
				"Could not write the source of {}, so it's outdated until the file changes again: {}",
				instance:GetFullName(),
				err
			)
		end
	end

	return function(instance: LuaSourceContainer, source: string)
		pending[instance] = source

		if writing[instance] then
			return
		end
		writing[instance] = true

		task.spawn(function()
			while pending[instance] ~= nil do
				local nextSource = pending[instance]
				pending[instance] = nil
				writeUntilItWorks(instance, nextSource)
			end

			writing[instance] = nil
		end)
	end
end

return createSourceWriter
