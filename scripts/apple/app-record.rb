#!/usr/bin/env ruby
# Does App Store Connect have an app record for a bundle id? TestFlight takes
# an upload only for one. The API registers a bundle id (the Developer
# portal's App ID) but cannot create an app record: that is App Store Connect
# -> Apps -> + -> New App, by the account holder.
#
#   ruby app-record.rb <bundle-id>
#
# Prints what it found (no secrets) and exits 0 with the record, 3 without
# one, 1 when the API could not be asked.

require_relative "asc"

bundle_id = ARGV[0] or abort("usage: app-record.rb <bundle-id>")

registered = Asc.bundle_id(bundle_id)
if registered
  puts "bundle id: #{bundle_id} is registered (platform #{registered["attributes"]["platform"]}, name '#{registered["attributes"]["name"]}')"
else
  puts "bundle id: #{bundle_id} is not registered yet (the profile step registers it)"
end

apps = Asc.api(:get, "/v1/apps?filter[bundleId]=#{URI.encode_www_form_component(bundle_id)}&limit=20")["data"]
  .select { |a| a["attributes"]["bundleId"] == bundle_id }
if apps.empty?
  puts "app record: none for #{bundle_id}"
  exit 3
end
apps.each do |a|
  puts "app record: '#{a["attributes"]["name"]}' (sku #{a["attributes"]["sku"]}, id #{a["id"]})"
end
