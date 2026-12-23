module KindleCatalog
  # A `notes` key while the device's catalog_notes switch is off. The API
  # answers 404 `notes_off`.
  class NotesOff < StandardError; end
end
