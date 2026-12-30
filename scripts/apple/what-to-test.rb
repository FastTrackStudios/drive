#!/usr/bin/env ruby
# After an upload: wait until Apple has processed a build, set its What to Test
# text, and say which internal groups have it.
#
#   ruby what-to-test.rb <bundle-id> <build-number> <notes.txt> [minutes]
#
# Exits 0 when the internal testers have the build, 3 when it is processed but
# in no internal group, 1 otherwise. Makes no group and invites nobody.
# Reads ASC_KEY_ID / ASC_ISSUER_ID / ASC_KEY_PATH from the environment.

require_relative "asc"

bundle_id, number, notes, minutes = ARGV
abort("usage: what-to-test.rb <bundle-id> <build-number> <notes.txt> [minutes]") unless notes
text = File.read(notes).strip
abort("#{notes} is empty") if text.empty?

app = Asc.api(:get, "/v1/apps?filter[bundleId]=#{URI.encode_www_form_component(bundle_id)}&limit=20")["data"]
  .find { |a| a["attributes"]["bundleId"] == bundle_id }
abort("no app record for #{bundle_id}") unless app

build = nil
state = nil
deadline = Time.now + (minutes || 30).to_i * 60
loop do
  build = Asc.api(:get, "/v1/builds?filter[app]=#{app["id"]}&filter[version]=#{number}&limit=1")["data"].first
  now = build ? build["attributes"]["processingState"] : "not there yet"
  puts "build #{number}: #{now}" if now != state
  state = now
  break if state == "VALID"
  abort("Apple refused build #{number}: #{state}") if %w[FAILED INVALID].include?(state)
  abort("build #{number} is still #{state}") if Time.now > deadline
  $stdout.flush
  sleep 20
end

said = Asc.api(:get, "/v1/builds/#{build["id"]}/betaBuildLocalizations?limit=50")["data"]
if said.empty?
  Asc.api(:post, "/v1/betaBuildLocalizations", { data: {
    type: "betaBuildLocalizations", attributes: { locale: "en-US", whatsNew: text },
    relationships: { build: { data: { type: "builds", id: build["id"] } } },
  } })
else
  said.each do |l|
    Asc.api(:patch, "/v1/betaBuildLocalizations/#{l["id"]}", { data: {
      type: "betaBuildLocalizations", id: l["id"], attributes: { whatsNew: text },
    } })
  end
end
puts "What to Test: set"

detail = Asc.api(:get, "/v1/builds/#{build["id"]}/buildBetaDetail")["data"]["attributes"]
puts "internal: #{detail["internalBuildState"]}"
groups = Asc.api(:get, "/v1/betaGroups?filter[app]=#{app["id"]}&limit=50")["data"]
inside = groups.select { |g| g["attributes"]["isInternalGroup"] }
have = inside.select do |g|
  g["attributes"]["hasAccessToAllBuilds"] ||
    Asc.api(:get, "/v1/betaGroups/#{g["id"]}/relationships/builds?limit=200")["data"].any? { |b| b["id"] == build["id"] }
end
puts "internal groups with it: #{have.empty? ? "none" : have.map { |g| g["attributes"]["name"] }.join(", ")}"
exit(have.empty? ? 3 : 0)
