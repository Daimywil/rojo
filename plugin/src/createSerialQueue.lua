--[[
	Creates a queue that handles one item at a time, in the order they were
	pushed. Handling an item may yield, and the next one waits for it.

	Events don't wait for a handler that yields, so changes from the server could
	otherwise overtake each other.
]]

local function createSerialQueue<T>(handle: (item: T) -> ())
	local items: { T } = {}
	local isHandling = false
	local isStopped = false

	local queue = {}

	function queue.push(item: T)
		if isStopped then
			return
		end

		table.insert(items, item)
		if isHandling then
			return
		end
		isHandling = true

		task.spawn(function()
			while #items > 0 and not isStopped do
				local nextItem = table.remove(items, 1) :: T
				-- An error has to be shown, but may not hold up the rest.
				local success, err = xpcall(handle, debug.traceback, nextItem)
				if not success then
					warn("[Rojo-Warn] " .. tostring(err))
				end
			end

			isHandling = false
		end)
	end

	function queue.stop()
		isStopped = true
		table.clear(items)
	end

	return queue
end

return createSerialQueue
