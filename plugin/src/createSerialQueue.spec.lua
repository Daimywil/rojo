return function()
	local createSerialQueue = require(script.Parent.createSerialQueue)

	it("handles items one at a time and in order", function()
		local log = {}
		local handling
		local queue = createSerialQueue(function(item)
			table.insert(log, "start " .. item)
			handling = coroutine.running()
			coroutine.yield()
			table.insert(log, "end " .. item)
		end)

		queue.push("a")
		queue.push("b")
		expect(table.concat(log, ", ")).to.equal("start a")
		task.spawn(handling)
		expect(table.concat(log, ", ")).to.equal("start a, end a, start b")
		task.spawn(handling)
		queue.push("c")
		task.spawn(handling)
		expect(table.concat(log, ", ")).to.equal("start a, end a, start b, end b, start c, end c")
	end)

	it("goes on after an error", function()
		local handled = {}
		local queue = createSerialQueue(function(item)
			if item == "bad" then
				error("this error is part of a test")
			end
			table.insert(handled, item)
		end)

		queue.push("bad")
		queue.push("good")
		expect(#handled).to.equal(1)
	end)

	it("handles nothing after it was stopped", function()
		local handled = {}
		local handling
		local queue = createSerialQueue(function(item)
			table.insert(handled, item)
			handling = coroutine.running()
			coroutine.yield()
		end)

		queue.push("a")
		queue.push("b")
		queue.stop()
		task.spawn(handling)
		queue.push("c")
		expect(table.concat(handled, " ")).to.equal("a")
	end)
end
