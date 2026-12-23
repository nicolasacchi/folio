# A Paperwhite 12 writes a byte order mark before every clippings entry.
# The parser used to strip only the first, so later entries were stored with
# the mark in their title and never matched a book. Drop those rows and import
# the stored raw file again; the fixed parser recreates them clean.
class ReimportClippingsWithByteOrderMarks < ActiveRecord::Migration[8.1]
  BOM = "\u{FEFF}".freeze

  def up
    device_ids = Annotation.where(source: "clippings").where("raw_title LIKE ?", "#{BOM}%").distinct.pluck(:device_id)
    device_ids.each do |device_id|
      Annotation.where(source: "clippings", device_id: device_id).where("raw_title LIKE ?", "#{BOM}%").delete_all
      raw = Library.base_root.join("clippings", "device-#{device_id}.txt")
      device = Device.find_by(id: device_id)
      Library::Clippings.import(device, File.binread(raw)) if device && raw.file?
    end
  end

  def down; end
end
