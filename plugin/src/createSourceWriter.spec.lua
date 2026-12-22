return function()
	local createSourceWriter = require(script.Parent.createSourceWriter)

	-- Stands in for Studio: `write` runs until `finish` is called.
	local function createStudio()
		local studio = { started = {}, sources = {}, direct = {}, waits = {}, running = nil }

		function studio.write(instance, source)
			table.insert(studio.started, source)
			studio.running = coroutine.running()
			local success = coroutine.yield()
			studio.running = nil
			if not success then
				error("Studio is busy")
			end
			studio.sources[instance] = source
		end

		function studio.writeDirectly(instance, source)
			studio.direct[instance] = source
		end

		function studio.wait(duration)
			table.insert(studio.waits, duration)
		end

		function studio.finish(success)
			task.spawn(studio.running, success)
		end

		return studio
	end

	it("writes a source right away", function()
		local studio = createStudio()
		local writeSource = createSourceWriter(studio)
		local module = Instance.new("ModuleScript")

		writeSource(module, "a")
		expect(#studio.started).to.equal(1)
		studio.finish(true)
		expect(studio.sources[module]).to.equal("a")
	end)

	it("tries again when Studio fails to write", function()
		local studio = createStudio()
		local writeSource = createSourceWriter(studio)
		local module = Instance.new("ModuleScript")

		writeSource(module, "a")
		studio.finish(false)
		studio.finish(false)
		expect(studio.sources[module]).to.equal(nil)
		studio.finish(true)
		expect(studio.sources[module]).to.equal("a")
		expect(#studio.waits).to.equal(2)
	end)

	it("writes in another way when Studio keeps failing", function()
		local studio = createStudio()
		local writeSource = createSourceWriter(studio)
		local module = Instance.new("ModuleScript")

		writeSource(module, "a")
		while studio.running ~= nil do
			studio.finish(false)
		end
		expect(studio.direct[module]).to.equal("a")

		-- It still works after that.
		writeSource(module, "b")
		studio.finish(true)
		expect(studio.sources[module]).to.equal("b")
	end)

	it("only writes the last of the sources that come in during a write", function()
		local studio = createStudio()
		local writeSource = createSourceWriter(studio)
		local module = Instance.new("ModuleScript")

		writeSource(module, "a")
		writeSource(module, "b")
		writeSource(module, "c")
		expect(#studio.started).to.equal(1)
		studio.finish(true)
		studio.finish(true)
		expect(studio.sources[module]).to.equal("c")
		expect(table.concat(studio.started, " ")).to.equal("a c")
	end)

	it("doesn't try an outdated source again", function()
		local studio = createStudio()
		local writeSource = createSourceWriter(studio)
		local module = Instance.new("ModuleScript")

		writeSource(module, "a")
		writeSource(module, "b")
		studio.finish(false)
		studio.finish(true)
		expect(studio.sources[module]).to.equal("b")
		expect(table.concat(studio.started, " ")).to.equal("a b")
	end)

	it("writes to other scripts at the same time", function()
		local studio = createStudio()
		local writeSource = createSourceWriter(studio)

		writeSource(Instance.new("ModuleScript"), "a")
		writeSource(Instance.new("ModuleScript"), "b")
		expect(#studio.started).to.equal(2)
	end)
end
