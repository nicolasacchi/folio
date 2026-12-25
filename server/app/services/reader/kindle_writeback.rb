require "zlib"
require "rubygems/package"

# Pushes a reading position from the in-browser reader into a copy of the
# reader's own .sdr bundle from a physical Kindle, so the existing
# device-sync pipeline (latest-content_mtime-wins among one reader's states,
# see ReadingState/Library) carries it back down to the hardware. Only
# rewrites Library::Krds position objects (lpr/fpr/...); every other bundle
# member is repacked verbatim.
#
# Write-back is per reader. The copy is made from the user's own bookmark on
# a Kindle, or from nobody's (a shared book no named reader has opened),
# never from another reader's: a bundle carries its reader's highlights and
# notes along with the position. It is stored under the web device as the
# state of whoever the bundle it continues belongs to: the user's own stays
# theirs, and nobody's stays nobody's, one shared bookmark as on the Kindle
# itself, so a shared book on a Kindle that opted in is offered it.
module Reader
  module KindleWriteback
    # reason is nil on success, otherwise one of:
    #   :writeback_disabled    no physical device has opted in
    #   :no_reading_state      no physical device has synced a bundle of this
    #                          reader's, or nobody's, for this book
    #   :stale                 basis_state is older than what's now on disk — caller should re-map
    #   :other_version         the bundle counts in another version of the book: a page of this one
    #                          next to highlights of that one is a sidecar of neither
    #   :no_position_objects   the latest bundle has no KRDS member with a rewritable position
    #   :oversized_member      a bundle member exceeded MAX_MEMBER_BYTES (see read_bundle)
    Result = Struct.new(:written, :reason, keyword_init: true)

    # Per-member cap mirroring Library::SidecarProgress::MAX_MEMBER_BYTES —
    # real .sdr members (KRDS blobs, thumbnails) are tiny, so this is only
    # ever hit by a crafted/corrupt bundle. Unlike SidecarProgress (which is
    # read-only and can just skip an oversized member), write-back must
    # reject the whole bundle instead: it repacks every member byte-
    # identically, so silently dropping one would corrupt the rewritten
    # bundle rather than just losing a bit of best-effort progress data.
    MAX_MEMBER_BYTES = 4.megabytes

    class OversizedMember < StandardError; end

    module_function

    def call(book:, offset:, basis_state: nil, user: nil)
      return not_written(:writeback_disabled) unless Device.physical.where(reader_writeback: true).exists?

      latest = latest_physical_state(book, user: user)
      return not_written(:no_reading_state) unless latest

      return not_written(:stale) if basis_state && latest.content_mtime > basis_state.content_mtime

      current = book.kindle_file&.delivery_sha256
      return not_written(:other_version) if latest.kindle_sha256 && latest.kindle_sha256 != current

      members = read_bundle(latest.absolute_path)
      write_at = [ Time.now, latest.content_mtime + 1 ].max
      rewritten, changed = rewrite_members(members, offset, write_at)
      return not_written(:no_position_objects) unless changed

      state = web_state(book, user: latest.user) ||
              ReadingState.new(book: book, device: Device.web_reader!, user: latest.user)
      state.store!(write_tar_gz(rewritten), content_mtime: write_at, kindle_sha256: latest.kindle_sha256)
      ParseSidecarJob.perform_later(state.id)

      Result.new(written: true, reason: nil)
    rescue Zlib::Error, Gem::Package::Error, Errno::ENOENT
      not_written(:unreadable_bundle)
    rescue OversizedMember
      not_written(:oversized_member)
    end

    def not_written(reason)
      Result.new(written: false, reason: reason)
    end

    # The state on a Kindle that is +user+'s to continue from: their own
    # (on their preferred Kindle when it has one for this book, otherwise
    # their newest), and when they have none, nobody's, picked the same way.
    # Never another reader's. Without a user: nobody's.
    def latest_physical_state(book, user: nil)
      physical = book.reading_states.joins(:device).merge(Device.physical)
      preferred = user&.preferred_kindle
      [ user&.id, nil ].uniq.each do |reader_id|
        states = physical.where(user_id: reader_id)
        state = (preferred && states.find_by(device_id: preferred.id)) || states.order(content_mtime: :desc).first
        return state if state
      end
      nil
    end

    # What was last written back in this book as +user+'s state (nil:
    # nobody's, the shared bookmark).
    def web_state(book, user:)
      ReadingState.find_by(book: book, device: Device.web_reader!, user_id: user&.id)
    end

    # -- bundle rebuild ------------------------------------------------

    # Keys are each member's full in-archive path (not basename — unlike
    # Library::SidecarProgress's read, which only needs to sniff content
    # and doesn't care about directory structure, write-back must repack
    # the bundle with the exact same member names).
    def read_bundle(path)
      members = {}
      Zlib::GzipReader.open(path.to_s) do |gz|
        Gem::Package::TarReader.new(gz) do |tar|
          tar.each do |entry|
            next unless entry.file?
            raise OversizedMember, "#{entry.full_name} is #{entry.size} bytes" if entry.size > MAX_MEMBER_BYTES

            members[entry.full_name] = entry.read.to_s.b
          end
        end
      end
      members
    end

    # Rewrites the position in every KRDS member that has one, leaving
    # everything else (non-KRDS members, and KRDS members with no
    # rewritable position, e.g. an annotation-only .mbp1) byte-identical.
    def rewrite_members(members, offset, at)
      changed = false
      rewritten = members.transform_values do |bytes|
        next bytes unless Library::Krds.krds?(bytes)

        updated = Library::Krds.update_positions(bytes, offset, at: at)
        next bytes unless updated

        changed = true
        updated
      end
      [ rewritten, changed ]
    end

    def write_tar_gz(members)
      tar_io = StringIO.new.tap { |io| io.set_encoding(Encoding::BINARY) }
      Gem::Package::TarWriter.new(tar_io) do |tar|
        members.each do |name, bytes|
          tar.add_file_simple(name, 0o644, bytes.bytesize) { |io| io.write(bytes) }
        end
      end

      gz_io = StringIO.new.tap { |io| io.set_encoding(Encoding::BINARY) }
      gz = Zlib::GzipWriter.new(gz_io)
      gz.write(tar_io.string)
      gz.close
      gz_io.string
    end
  end
end
