#!/usr/bin/env ruby
# Mint an App Store provisioning profile for Drive's iPhone app through the
# App Store Connect API and install it, so `codesign` can sign the build for
# TestFlight.
#
# Ensures the bundle id exists, finds the team's Distribution certificate,
# then creates an IOS_APP_STORE profile of the given NAME. A profile of that
# exact name is replaced; no other is touched. NAME is Drive's own
# ("Drive App Store" for an upload, "Drive App Store Build" for a build-only
# run), never one that Task's or Studio's builds sign with: the API's name
# filter matches substrings, so this deletes only what is named exactly NAME.
#
#   ruby mint-app-store-profile.rb <bundle-id> <profile-name>
#
# Prints PROFILE_PATH=… and PROFILE_UUID=…. Reads ASC_KEY_ID / ASC_ISSUER_ID /
# ASC_KEY_PATH from the environment (source ~/.appstoreconnect/config.env).

require_relative "asc"
require "fileutils"

BUNDLE_ID = ARGV[0] or abort("usage: mint-app-store-profile.rb <bundle-id> <profile-name>")
PROFILE_NAME = ARGV[1] or abort("usage: mint-app-store-profile.rb <bundle-id> <profile-name>")
PROFILE_TYPE = "IOS_APP_STORE"

# ── 1. Signing certificate ───────────────────────────────────────────────
certs = Asc.api(:get, "/v1/certificates?filter[certificateType]=DISTRIBUTION&limit=50")["data"]
abort("no DISTRIBUTION certificate in the team: it is made by Task's scripts/apple/mint-dist-cert.rb") if certs.empty?
cert_id = certs.first["id"]
puts "cert: #{certs.first["attributes"]["name"]}"

# ── 2. Bundle id (create if missing) ─────────────────────────────────────
bundle = Asc.bundle_id(BUNDLE_ID)
if bundle.nil?
  puts "creating bundle id #{BUNDLE_ID}"
  bundle = Asc.api(:post, "/v1/bundleIds", {
    data: { type: "bundleIds", attributes: {
      identifier: BUNDLE_ID, name: "FastTrack Drive", platform: "IOS"
    } }
  })["data"]
end
puts "bundle id: #{BUNDLE_ID} (platform #{bundle["attributes"]["platform"]})"
unless %w[IOS UNIVERSAL].include?(bundle["attributes"]["platform"])
  abort("#{BUNDLE_ID} is registered for #{bundle["attributes"]["platform"]} only; an iPhone app needs it registered for IOS or UNIVERSAL")
end

# ── 3. Profile (delete the same-named, then create) ──────────────────────
existing = Asc.api(:get, "/v1/profiles?filter[name]=#{URI.encode_www_form_component(PROFILE_NAME)}&limit=50")["data"]
existing.select { |p| p["attributes"]["name"] == PROFILE_NAME }.each do |p|
  puts "deleting stale profile #{p["id"]}"
  Asc.api(:delete, "/v1/profiles/#{p["id"]}")
end

profile = Asc.api(:post, "/v1/profiles", {
  data: {
    type: "profiles",
    attributes: { name: PROFILE_NAME, profileType: PROFILE_TYPE },
    relationships: {
      bundleId: { data: { type: "bundleIds", id: bundle["id"] } },
      certificates: { data: [{ type: "certificates", id: cert_id }] },
    },
  }
})["data"]

content = Base64.decode64(profile["attributes"]["profileContent"])
dir = File.expand_path("~/Library/Developer/Xcode/UserData/Provisioning Profiles")
FileUtils.mkdir_p(dir)
out = File.join(dir, "#{profile["attributes"]["uuid"]}.mobileprovision")
File.binwrite(out, content)
puts "PROFILE_PATH=#{out}"
puts "PROFILE_UUID=#{profile["attributes"]["uuid"]}"
