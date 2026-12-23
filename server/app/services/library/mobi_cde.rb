# Read-only extractor for the Kindle catalog identity embedded in
# MOBI/AZW/AZW3 files: EXTH record 113/504 (ASIN — for calibre output a
# uuid) and 501 (cdeType, "EBOK"/"PDOC").
#
# Why it matters: firmware only auto-generates Library thumbnails for
# PDOC files. For cdeType=EBOK it expects to fetch the cover from Amazon
# by ASIN — which never resolves for calibre uuids — so sideloaded EBOK
# books render as cover-less half-height rows. Knowing the exact
# ASIN/cdeType lets the manifest deliver a thumbnail named
# `thumbnail_<asin>_<cdeType>_portrait.jpg`, which the firmware picks up.
#
# PalmDB layout: 78-byte header, then 8 bytes per record entry (offset +
# flags). Record 0 holds the PalmDOC header (16 bytes), the MOBI header,
# then the EXTH block ("EXTH", length, count, then (type,len,data) records).
module Library
  module MobiCde
    EXTH_ASIN = [ 113, 504 ].freeze
    EXTH_CDE_TYPE = 501

    module_function

    def parse(path)
      empty = { asin: nil, cde_type: nil }
      records = exth_records(path)
      return empty unless records

      asin = EXTH_ASIN.filter_map { |type| clean(records[type]) }.first
      { asin: asin, cde_type: clean(records[EXTH_CDE_TYPE]) }
    rescue Errno::ENOENT, Errno::EACCES
      empty
    end

    def exth_records(path)
      File.open(path, "rb") do |io|
        header = io.read(86)
        return nil unless header && header.bytesize == 86

        num_records = header[76, 2].unpack1("n")
        return nil if num_records < 2

        rec0_offset = header[78, 4].unpack1("N")
        io.seek(78 + 8)
        rec1_offset = io.read(4)&.unpack1("N")
        return nil unless rec1_offset && rec1_offset > rec0_offset

        io.seek(rec0_offset)
        rec0 = io.read([ rec1_offset - rec0_offset, 128 * 1024 ].min)
        return nil unless rec0 && rec0[16, 4] == "MOBI"

        mobi_length = rec0[20, 4].unpack1("N")
        exth_offset = 16 + mobi_length
        return nil unless rec0[exth_offset, 4] == "EXTH"

        count = rec0[exth_offset + 8, 4].unpack1("N")
        pos = exth_offset + 12
        records = {}
        count.times do
          type, length = rec0[pos, 8]&.unpack("NN")
          break if type.nil? || length.nil? || length < 8 || pos + length > rec0.bytesize
          records[type] ||= rec0[pos + 8, length - 8]
          pos += length
        end
        records
      end
    end

    IMAGE_MAGICS = [ "\xFF\xD8\xFF".b, "\x89PNG".b, "GIF8".b ].freeze
    # Offset of "first image index" inside record 0 (PalmDOC header 16 +
    # 92 into the MOBI header), and the header length needed to hold it.
    FIRST_IMAGE_FIELD = 108
    MIN_MOBI_LENGTH_FOR_IMAGES = 96
    EXTH_COVER_OFFSET = 201
    NO_COVER = 0xFFFFFFFF

    # True only when EXTH 201 (cover offset, relative to the first image
    # record) lands on a record that really starts like a JPEG/PNG/GIF.
    # A record that merely exists is not enough: a dangling one (index past
    # the record table, 0xFFFFFFFF, or pointing at a non-image) makes
    # calibre report "No cover found" and the Kindle draw a blank tile.
    def cover_resolvable?(path)
      cover = exth_records(path)&.dig(EXTH_COVER_OFFSET)
      return false unless cover && cover.bytesize == 4

      cover_offset = cover.unpack1("N")
      return false if cover_offset == NO_COVER

      File.open(path, "rb") do |io|
        header = io.read(78)
        return false unless header && header.bytesize == 78

        count = header[76, 2].unpack1("n")
        table = io.read(count * 8)
        return false unless table && table.bytesize == count * 8

        rec0 = table[0, 4].unpack1("N")
        io.seek(rec0)
        record = io.read(FIRST_IMAGE_FIELD + 4)
        return false unless record && record.bytesize == FIRST_IMAGE_FIELD + 4 && record[16, 4] == "MOBI"
        return false if record[20, 4].unpack1("N") < MIN_MOBI_LENGTH_FOR_IMAGES

        first_image = record[FIRST_IMAGE_FIELD, 4].unpack1("N")
        return false if first_image == NO_COVER

        index = first_image + cover_offset
        return false unless index.positive? && index < count

        io.seek(table[index * 8, 4].unpack1("N"))
        magic = io.read(4)
        !magic.nil? && IMAGE_MAGICS.any? { |m| magic.start_with?(m) }
      end
    rescue Errno::ENOENT, Errno::EACCES
      false
    end

    def clean(value)
      value&.dup&.force_encoding(Encoding::UTF_8)&.scrub&.strip.presence
    end
  end
end
