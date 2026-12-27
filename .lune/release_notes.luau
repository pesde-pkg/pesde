local fs = require("@lune/fs")
local process = require("@lune/process")

local CHANGELOGS = {
	["pesde"] = "CHANGELOG.md",
	["pesde-registry"] = "crates/registry/CHANGELOG.md",
}

local crate, version, output = process.args[1], process.args[2], process.args[3]
assert(crate and version, "usage: release_notes <crate> <version> [output file]")

local path = assert(CHANGELOGS[crate], `unknown crate {crate}`)
local contents = string.gsub(fs.readFile(path), "\r\n", "\n")

local heading = `## [{version}]`
local definition = `[{version}]: `
local date: string?, link: string?
local body = {}
local inSection = false

for _, line in string.split(contents, "\n") do
	if string.sub(line, 1, #definition) == definition then
		link = string.sub(line, #definition + 1)
	end

	if string.match(line, "^## ") or string.match(line, "^%[[^%]]+%]: ") then
		inSection = string.sub(line, 1, #heading) == heading
		if inSection then
			date = string.sub(line, #heading + 1)
		end
	elseif inSection then
		table.insert(body, line)
	end
end

assert(date, `{path} has no section for {version}`)

local text = string.match(table.concat(body, "\n"), "^%s*(.-)%s*$") :: string
assert(text ~= "", `the section for {version} in {path} is empty`)

local title = if link then `[{version}]({link})` else version
local notes = `## {title}{date}\n\n{text}\n`

if crate == "pesde-registry" then
	notes ..= `\nDocker image: \`{process.env.REGISTRY_IMAGE}:{version}\`\n`
end

if output then
	fs.writeFile(output, notes)
else
	print(notes)
end
