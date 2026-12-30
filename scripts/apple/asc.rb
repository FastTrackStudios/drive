# The App Store Connect API, for the scripts beside this one (required, not
# run). Reads ASC_KEY_ID / ASC_ISSUER_ID / ASC_KEY_PATH from the environment
# (`source ~/.appstoreconnect/config.env` first). The key stays on the machine
# that has it; nothing here prints it or the token made from it.

require "openssl"
require "json"
require "base64"
require "net/http"
require "uri"

module Asc
  BASE = "https://api.appstoreconnect.apple.com"

  KEY_ID = ENV.fetch("ASC_KEY_ID")
  ISSUER_ID = ENV.fetch("ASC_ISSUER_ID")
  KEY_PATH = ENV.fetch("ASC_KEY_PATH")

  # A JWT (ES256) the API takes for twenty minutes at most.
  def self.jwt
    header = { alg: "ES256", kid: KEY_ID, typ: "JWT" }
    now = Time.now.to_i
    payload = { iss: ISSUER_ID, iat: now, exp: now + 1000, aud: "appstoreconnect-v1" }
    seg = ->(h) { Base64.urlsafe_encode64(JSON.dump(h), padding: false) }
    input = "#{seg.call(header)}.#{seg.call(payload)}"
    key = OpenSSL::PKey::EC.new(File.read(KEY_PATH))
    der = key.sign(OpenSSL::Digest.new("SHA256"), input)
    # DER ECDSA signature -> raw r||s (64 bytes) for JOSE.
    asn1 = OpenSSL::ASN1.decode(der)
    r = asn1.value[0].value.to_s(2).rjust(32, "\x00")
    s = asn1.value[1].value.to_s(2).rjust(32, "\x00")
    "#{input}.#{Base64.urlsafe_encode64(r + s, padding: false)}"
  end

  # One request; the parsed answer. A refusal ends the script with the
  # API's own words (they carry no secret).
  def self.api(method, path, body = nil)
    uri = URI("#{BASE}#{path}")
    req = case method
          when :get then Net::HTTP::Get.new(uri)
          when :post then Net::HTTP::Post.new(uri)
          when :patch then Net::HTTP::Patch.new(uri)
          when :delete then Net::HTTP::Delete.new(uri)
          end
    req["Authorization"] = "Bearer #{jwt}"
    req["Content-Type"] = "application/json"
    req.body = JSON.dump(body) if body
    res = Net::HTTP.start(uri.host, uri.port, use_ssl: true) { |h| h.request(req) }
    unless res.code.to_i.between?(200, 299)
      abort("API #{method} #{path} -> #{res.code}\n#{res.body}")
    end
    (res.body.nil? || res.body.empty?) ? {} : JSON.parse(res.body)
  end

  # The bundle id registered as exactly `identifier`, or nil. The API's
  # `filter[identifier]` is a substring match ("app.foo" also returns
  # "app.foo.rig"), so the identifier is checked here.
  def self.bundle_id(identifier)
    api(:get, "/v1/bundleIds?filter[identifier]=#{URI.encode_www_form_component(identifier)}&limit=200")["data"]
      .find { |b| b["attributes"]["identifier"] == identifier }
  end
end
