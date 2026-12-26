# Rate limiting for the device API (/api/v1/*), which the real Kindle
# daemon polls with its per-device token roughly every 30s. During an
# active sync it bursts: one manifest fetch, N book + thumbnail downloads,
# a device/status POST, a clippings PUT, a vocabulary PUT, and a reading-state PUT per book
# whose progress changed — realistically well under 40 requests inside
# that burst, EXCLUDING book files: the daemon fetches those in 4 MiB Range
# chunks (a 1 GB book is ~256 requests), so file downloads count against
# their own, larger budget below instead of starving everything else. The
# limits are set generously above real traffic (~10x for the rest) so a real
# device is never throttled in normal operation; they exist only to stop a
# runaway or abusive client (a bug in a daemon fork, a leaked token
# replayed by a script, etc).
#
# Do NOT tighten these without first re-measuring real daemon traffic —
# see the burst description above.
class Rack::Attack
  Rack::Attack.cache.store = Rails.cache

  # Broad ceiling across the whole device API, keyed by the device's own
  # token so one device's traffic can never count against another's
  # budget. Falls back to IP only for the rare unauthenticated/malformed
  # request (which authenticate_device! rejects anyway).
  DEVICE_API_LIMIT = 300
  DEVICE_API_PERIOD = 1.minute

  # Book file downloads (chunked, see above): a separate counter.
  FILE_PATH = %r{\A/api/v1/books/[^/]+/file\z}
  FILE_LIMIT = 1200
  FILE_PERIOD = 1.minute

  # Other programs (Api::V1::LibraryController) are not a device's traffic: they
  # have limits of their own, by the token of the program (its digest: the
  # counters are kept in the cache database). A book they send is up to 200 MB
  # and a few runs of Calibre. What they read is the list of their books every
  # few minutes, and then the notes of each book where the list shows a change.
  LIBRARY_PATH = "/api/v1/library".freeze
  LIBRARY_PREFIX = "#{LIBRARY_PATH}/".freeze
  LIBRARY_LIMIT = 20
  LIBRARY_READ_LIMIT = 120
  LIBRARY_PERIOD = 1.minute

  def self.library_import?(req) = req.put? && req.path.start_with?(LIBRARY_PREFIX)
  def self.library_read?(req) = req.get? && (req.path == LIBRARY_PATH || req.path.start_with?(LIBRARY_PREFIX))

  def self.program(req)
    token = req.get_header("HTTP_AUTHORIZATION").to_s[/\ABearer (.+)\z/, 1]
    token ? Digest::SHA256.hexdigest(token) : req.ip
  end

  throttle("library/imports", limit: LIBRARY_LIMIT, period: LIBRARY_PERIOD) do |req|
    program(req) if library_import?(req)
  end

  throttle("library/reads", limit: LIBRARY_READ_LIMIT, period: LIBRARY_PERIOD) do |req|
    program(req) if library_read?(req)
  end

  throttle("device_api/token", limit: DEVICE_API_LIMIT, period: DEVICE_API_PERIOD) do |req|
    if req.path.start_with?("/api/v1/") && !(req.get? && req.path.match?(FILE_PATH)) && !library_import?(req) &&
        !library_read?(req)
      req.get_header("HTTP_X_API_TOKEN").presence || req.ip
    end
  end

  throttle("device_api/files", limit: FILE_LIMIT, period: FILE_PERIOD) do |req|
    if req.get? && req.path.match?(FILE_PATH)
      req.get_header("HTTP_X_API_TOKEN").presence || req.ip
    end
  end

  # Tighter limit specifically on the large-body write endpoints (reading
  # state bundles up to 20MB, clippings and the vocabulary up to 10MB — see
  # Api::V1::ReadingStatesController::MAX_BUNDLE_BYTES,
  # Api::V1::ClippingsController::MAX_SIZE and
  # Api::V1::VocabulariesController::MAX_SIZE, all left untouched here). A
  # real sync writes a handful of these per pass, nowhere near this limit;
  # it guards against a client repeatedly hammering the expensive-to-store
  # endpoints rather than just polling for reads.
  WRITE_HEAVY_LIMIT = 60
  WRITE_HEAVY_PERIOD = 1.minute
  WRITE_HEAVY_PATHS = %r{\A/api/v1/(books/[^/]+/reading_state|clippings|vocabulary)\z}

  throttle("device_api/writes", limit: WRITE_HEAVY_LIMIT, period: WRITE_HEAVY_PERIOD) do |req|
    if req.put? && req.path.match?(WRITE_HEAVY_PATHS)
      req.get_header("HTTP_X_API_TOKEN").presence || req.ip
    end
  end

  # /kosync is reachable by anyone who knows the URL (open registration by
  # default — see KosyncCredential.open_registration?), unlike /api/v1
  # which requires a pre-provisioned device token, so it gets its own
  # ceiling rather than sharing the device API's. Keyed by the kosync
  # username header, the only stable identity even the unauthenticated
  # register/login calls carry; falls back to IP otherwise. KOReader's own
  # push is client-debounced to ~25s (KOSyncQueue) and a pull happens at
  # most once per book open, so a real client stays far under this even
  # syncing several books back-to-back.
  KOSYNC_LIMIT = 120
  KOSYNC_PERIOD = 1.minute

  throttle("kosync/user", limit: KOSYNC_LIMIT, period: KOSYNC_PERIOD) do |req|
    if req.path.start_with?("/kosync/")
      req.get_header("HTTP_X_AUTH_USER").presence || req.ip
    end
  end

  # /opds authenticates real User passwords over HTTP Basic on EVERY
  # request (Opds::BaseController#authenticate_opds_user!), so an
  # unthrottled OPDS surface is a bcrypt-cost password-guessing oracle.
  # Two layers:
  #
  # 1. The broad per-IP ceiling here, sized for a real OPDS client: one
  #    feed page turn is the feed itself plus a cover/thumbnail fetch per
  #    visible entry (PER_PAGE = 48, see Opds::BaseController), so a burst
  #    is realistically ~100 requests; this sits ~3x above that per minute.
  #    Do NOT tighten without re-measuring a KOReader/Thorium browsing
  #    session — covers and book files are served under /opds too.
  #
  # 2. The stricter failed-attempt throttle lives in Opds::BaseController,
  #    not here: Rack::Attack decides in the request phase, before the app
  #    runs, so it cannot tell a wrong-password request (which runs bcrypt
  #    and returns 401) from a valid one — every OPDS request carries the
  #    same Basic credentials, legit browsing included. The controller
  #    counts actual 401s per ip+username and 429s once
  #    Opds::BaseController::AUTH_FAILURE_LIMIT is hit.
  OPDS_LIMIT = 300
  OPDS_PERIOD = 1.minute

  throttle("opds/ip", limit: OPDS_LIMIT, period: OPDS_PERIOD) do |req|
    req.ip if req.path == "/opds" || req.path.start_with?("/opds/")
  end

  # The Kindle catalog (see Api::V1::Catalog::BaseController) shares the broad
  # ceiling above and adds one for its four POSTs (send, remove, keep, make it
  # mine): a person taps these, so 20 a minute is far above any real use.
  CATALOG_PREFIX = "/api/v1/catalog/".freeze
  CATALOG_MUTATION_LIMIT = 20
  CATALOG_MUTATION_PERIOD = 1.minute

  throttle("catalog/mutations", limit: CATALOG_MUTATION_LIMIT, period: CATALOG_MUTATION_PERIOD) do |req|
    if req.post? && req.path.start_with?(CATALOG_PREFIX)
      req.get_header("HTTP_X_API_TOKEN").presence || req.ip
    end
  end

  # Rack::Attack's own throttled answer is `text/plain`. Everything else under
  # /api/v1/catalog/ is JSON with `ok`, and kindled reads the code first, so
  # there (and only there) the same 429 and the same Retry-After carry
  # `{"ok":false,"error":"rate_limited"}`. Every other path is answered exactly
  # as before.
  PLAIN_THROTTLED_RESPONDER = Rack::Attack.configuration.throttled_responder

  self.throttled_responder = lambda do |req|
    status, headers, body = PLAIN_THROTTLED_RESPONDER.call(req)
    next [ status, headers, body ] unless req.path.start_with?(CATALOG_PREFIX)

    json = headers.reject { |name, _| name.to_s.casecmp?("content-type") }
      .merge("content-type" => "application/json; charset=utf-8")
    [ status, json, [ { ok: false, error: "rate_limited" }.to_json ] ]
  end

  # Let a throttled client know when to retry instead of hammering
  # immediately (same spirit as the Retry-After the API already sends on a
  # busy-database 503 — see Api::V1::BaseController).
  self.throttled_response_retry_after_header = true
end

# Never let this affect the test suite (it would make timing/order-
# dependent request specs flaky); the one spec that exercises the
# throttle directly flips this on locally and resets it afterwards.
Rack::Attack.enabled = !Rails.env.test?
