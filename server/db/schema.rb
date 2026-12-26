# This file is auto-generated from the current state of the database. Instead
# of editing this file, please use the migrations feature of Active Record to
# incrementally modify your database, and then regenerate this schema definition.
#
# This file is the source Rails uses to define your schema when running `bin/rails
# db:schema:load`. When creating a new database, `bin/rails db:schema:load` tends to
# be faster and is potentially less error prone than running all of your
# migrations from scratch. Old migrations may fail to apply correctly if those
# migrations use external dependencies or application code.
#
# It's strongly recommended that you check this file into your version control system.

ActiveRecord::Schema[8.1].define(version: 2026_12_26_120000) do
  create_table "annotations", force: :cascade do |t|
    t.datetime "added_at"
    t.integer "book_id"
    t.text "cfi"
    t.string "color"
    t.text "content"
    t.datetime "created_at", null: false
    t.integer "device_id", null: false
    t.string "fingerprint", null: false
    t.string "kind", default: "highlight", null: false
    t.integer "location_end"
    t.integer "location_start"
    t.text "note"
    t.integer "page"
    t.string "raw_author"
    t.string "raw_title", null: false
    t.string "source", default: "clippings", null: false
    t.datetime "updated_at", null: false
    t.integer "position_start"
    t.integer "position_end"
    t.integer "user_id"
    t.string "kindle_sha256"
    t.string "cfi_sha256"
    t.text "passage"
    t.index ["book_id", "added_at"], name: "index_annotations_on_book_id_and_added_at"
    t.index ["book_id"], name: "index_annotations_on_book_id"
    t.index ["device_id", "fingerprint"], name: "index_annotations_on_device_id_and_fingerprint", unique: true
    t.index ["device_id"], name: "index_annotations_on_device_id"
    t.index ["kind"], name: "index_annotations_on_kind"
    t.index ["user_id"], name: "index_annotations_on_user_id"
  end

  create_table "book_files", force: :cascade do |t|
    t.string "asin"
    t.boolean "available", default: true, null: false
    t.integer "book_id", null: false
    t.datetime "cde_parsed_at"
    t.string "cde_type"
    t.datetime "created_at", null: false
    t.string "format", null: false
    t.string "ocr_path"
    t.string "ocr_sha256"
    t.integer "ocr_size"
    t.string "ocr_source_sha256"
    t.string "path", null: false
    t.datetime "prepared_at"
    t.string "prepared_path"
    t.string "prepared_sha256"
    t.integer "prepared_size"
    t.string "prepared_source_sha256"
    t.string "sha256", null: false
    t.integer "size", null: false
    t.string "source", default: "upload", null: false
    t.string "text_engine", default: "layer", null: false
    t.string "text_kindle_path"
    t.string "text_kindle_sha256"
    t.integer "text_kindle_size"
    t.string "text_path"
    t.string "text_sha256"
    t.integer "text_size"
    t.string "text_source_sha256"
    t.datetime "updated_at", null: false
    t.string "drm"
    t.datetime "drm_checked_at"
    t.index ["book_id", "format"], name: "index_book_files_on_book_id_and_format", unique: true
    t.index ["book_id"], name: "index_book_files_on_book_id"
    t.index ["path"], name: "index_book_files_on_path", unique: true
    t.index ["sha256"], name: "index_book_files_on_sha256"
  end

  create_table "books", force: :cascade do |t|
    t.string "author"
    t.string "category"
    t.datetime "created_at", null: false
    t.text "description"
    t.datetime "enriched_at"
    t.string "enrichment_source"
    t.boolean "fulltext_enabled", default: false, null: false
    t.boolean "has_fulltext", default: false, null: false
    t.string "language"
    t.string "public_id", null: false
    t.integer "published_year"
    t.string "series"
    t.float "series_index"
    t.string "title", null: false
    t.datetime "updated_at", null: false
    t.boolean "external_entry", default: false, null: false
    t.string "store"
    t.string "external_url"
    t.date "purchased_on"
    t.boolean "drm_free_available", default: false, null: false
    t.string "drm_free_hint"
    t.text "note"
    t.string "import_key"
    t.index "lower(title)", name: "index_books_on_lower_title"
    t.index ["author"], name: "index_books_on_author"
    t.index ["category"], name: "index_books_on_category"
    t.index ["created_at"], name: "index_books_on_created_at"
    t.index ["drm_free_available"], name: "index_books_on_drm_free_available"
    t.index ["external_entry"], name: "index_books_on_external_entry"
    t.index ["fulltext_enabled"], name: "index_books_on_fulltext_enabled"
    t.index ["has_fulltext"], name: "index_books_on_has_fulltext"
    t.index ["import_key"], name: "index_books_on_import_key", unique: true
    t.index ["public_id"], name: "index_books_on_public_id", unique: true
    t.index ["series"], name: "index_books_on_series"
    t.index ["title"], name: "index_books_on_title"
  end

  create_table "child_books", force: :cascade do |t|
    t.integer "user_id", null: false
    t.integer "book_id", null: false
    t.boolean "allowed", null: false
    t.datetime "created_at", null: false
    t.datetime "updated_at", null: false
    t.index ["book_id"], name: "index_child_books_on_book_id"
    t.index ["user_id", "book_id"], name: "index_child_books_on_user_id_and_book_id", unique: true
  end

  create_table "conversions", force: :cascade do |t|
    t.integer "book_file_id", null: false
    t.integer "book_id", null: false
    t.datetime "created_at", null: false
    t.text "error"
    t.datetime "finished_at"
    t.string "kind", default: "calibre", null: false
    t.datetime "started_at"
    t.string "status", default: "pending", null: false
    t.string "target_format", null: false
    t.datetime "updated_at", null: false
    t.string "source_sha256"
    t.index ["book_file_id"], name: "index_conversions_on_book_file_id"
    t.index ["book_id", "target_format"], name: "index_conversions_on_active_book_target", unique: true, where: "status IN ('pending', 'running')"
    t.index ["book_id"], name: "index_conversions_on_book_id"
  end

  create_table "deliveries", force: :cascade do |t|
    t.integer "book_id", null: false
    t.datetime "created_at", null: false
    t.datetime "delivered_at"
    t.integer "device_id", null: false
    t.string "evict_reason"
    t.datetime "evict_requested_at"
    t.datetime "removed_at"
    t.datetime "updated_at", null: false
    t.string "variant", default: "auto", null: false
    t.boolean "disambiguated"
    t.string "requested_via"
    t.integer "user_id"
    t.string "delivered_sha256"
    t.integer "keep_days"
    t.index ["book_id", "device_id"], name: "index_deliveries_on_book_id_and_device_id", unique: true
    t.index ["book_id"], name: "index_deliveries_on_book_id"
    t.index ["device_id", "evict_requested_at"], name: "index_deliveries_on_device_active", where: "removed_at IS NULL"
    t.index ["device_id"], name: "index_deliveries_on_device_id"
    t.index ["user_id"], name: "index_deliveries_on_user_id"
  end

  create_table "device_syncs", force: :cascade do |t|
    t.integer "battery_percent"
    t.datetime "created_at", null: false
    t.integer "device_id", null: false
    t.integer "downloaded_count", default: 0, null: false
    t.integer "duration_ms"
    t.integer "error_count", default: 0, null: false
    t.bigint "free_bytes"
    t.integer "removed_count", default: 0, null: false
    t.integer "sdr_applied_count", default: 0, null: false
    t.integer "sdr_pushed_count", default: 0, null: false
    t.json "error_messages"
    t.json "skipped"
    t.index ["device_id", "created_at"], name: "index_device_syncs_on_device_id_and_created_at"
    t.index ["device_id"], name: "index_device_syncs_on_device_id"
  end

  create_table "devices", force: :cascade do |t|
    t.boolean "auto_evict", default: false, null: false
    t.integer "battery_percent"
    t.datetime "created_at", null: false
    t.boolean "experiments_frozen"
    t.string "firmware_version"
    t.bigint "free_bytes"
    t.boolean "freeze_experiments", default: false, null: false
    t.string "kind", default: "kindle", null: false
    t.string "kindled_version"
    t.datetime "last_seen_at"
    t.datetime "last_sync_at"
    t.integer "low_space_threshold_mb", default: 500, null: false
    t.integer "main_user_id"
    t.boolean "modern_reader_pinned", default: false, null: false
    t.string "name", null: false
    t.string "reader_mode"
    t.datetime "reader_settings_applied_at"
    t.boolean "reader_writeback", default: false, null: false
    t.string "serial"
    t.datetime "status_reported_at"
    t.string "token_digest", null: false
    t.bigint "total_bytes"
    t.datetime "updated_at", null: false
    t.boolean "paused", default: false, null: false
    t.boolean "daemon_paused"
    t.integer "clock_skew_secs"
    t.json "daemon_features"
    t.json "orphans"
    t.boolean "catalog_enabled", default: false, null: false
    t.boolean "catalog_notes", default: false, null: false
    t.boolean "reader_profiles", default: true, null: false
    t.string "leave_code"
    t.integer "queue_mark", default: 0, null: false
    t.string "lan_address"
    t.index ["kind"], name: "index_devices_on_kind"
    t.index ["main_user_id"], name: "index_devices_on_main_user_id"
    t.index ["token_digest"], name: "index_devices_on_token_digest", unique: true
  end

  create_table "import_files", force: :cascade do |t|
    t.integer "book_file_id"
    t.datetime "created_at", null: false
    t.string "message"
    t.datetime "mtime", null: false
    t.string "path", null: false
    t.string "sha256"
    t.bigint "size", null: false
    t.string "status", default: "imported", null: false
    t.datetime "updated_at", null: false
    t.index ["book_file_id"], name: "index_import_files_on_book_file_id"
    t.index ["path"], name: "index_import_files_on_path", unique: true
    t.index ["sha256"], name: "index_import_files_on_sha256"
    t.index ["status"], name: "index_import_files_on_status"
  end

  create_table "import_tokens", force: :cascade do |t|
    t.integer "user_id", null: false
    t.string "name", null: false
    t.string "token_digest", null: false
    t.datetime "last_used_at"
    t.datetime "created_at", null: false
    t.datetime "updated_at", null: false
    t.index ["token_digest"], name: "index_import_tokens_on_token_digest", unique: true
    t.index ["user_id"], name: "index_import_tokens_on_user_id"
  end

  create_table "kindle_lookups", force: :cascade do |t|
    t.integer "device_id", null: false
    t.integer "user_id"
    t.integer "book_id"
    t.string "lookup_key", null: false
    t.string "word", null: false
    t.string "stem"
    t.string "lang"
    t.string "book_title"
    t.string "book_author"
    t.text "passage"
    t.datetime "looked_up_at", null: false
    t.string "outcome", default: "waiting", null: false
    t.datetime "created_at", null: false
    t.datetime "updated_at", null: false
    t.index ["book_id"], name: "index_kindle_lookups_on_book_id"
    t.index ["device_id", "lookup_key"], name: "index_kindle_lookups_on_device_id_and_lookup_key", unique: true
    t.index ["device_id", "outcome"], name: "index_kindle_lookups_on_device_id_and_outcome"
    t.index ["device_id"], name: "index_kindle_lookups_on_device_id"
    t.index ["user_id"], name: "index_kindle_lookups_on_user_id"
  end

  create_table "kosync_credentials", force: :cascade do |t|
    t.datetime "created_at", null: false
    t.string "key_digest", null: false
    t.datetime "updated_at", null: false
    t.integer "user_id"
    t.string "username", null: false
    t.index ["user_id"], name: "index_kosync_credentials_on_user_id"
    t.index ["username"], name: "index_kosync_credentials_on_username", unique: true
  end

  create_table "kosync_progresses", force: :cascade do |t|
    t.datetime "created_at", null: false
    t.string "device"
    t.string "device_id"
    t.string "document", null: false
    t.integer "kosync_credential_id", null: false
    t.text "metadata"
    t.float "percentage", null: false
    t.text "progress", null: false
    t.integer "synced_at", null: false
    t.datetime "updated_at", null: false
    t.index ["kosync_credential_id", "document"], name: "index_kosync_progresses_on_credential_and_document", unique: true
    t.index ["kosync_credential_id"], name: "index_kosync_progresses_on_kosync_credential_id"
  end

  create_table "reader_positions", force: :cascade do |t|
    t.integer "book_id", null: false
    t.text "cfi"
    t.text "context"
    t.datetime "created_at", null: false
    t.float "fraction"
    t.float "percent"
    t.datetime "updated_at", null: false
    t.integer "user_id", null: false
    t.string "variant", default: "", null: false
    t.integer "kindle_position"
    t.integer "kindle_length"
    t.boolean "kindle_exact"
    t.string "kindle_sha256"
    t.datetime "kindle_located_for"
    t.string "cfi_sha256"
    t.index ["book_id", "user_id", "variant"], name: "index_reader_positions_on_book_id_and_user_id_and_variant", unique: true
    t.index ["book_id"], name: "index_reader_positions_on_book_id"
    t.index ["user_id"], name: "index_reader_positions_on_user_id"
  end

  create_table "reading_samples", force: :cascade do |t|
    t.integer "book_id", null: false
    t.integer "device_id", null: false
    t.integer "user_id"
    t.datetime "sampled_at", null: false
    t.datetime "content_mtime"
    t.float "progress_percent"
    t.integer "last_position"
    t.string "source", default: "kindle", null: false
    t.datetime "created_at", null: false
    t.datetime "updated_at", null: false
    t.index ["book_id", "device_id", "sampled_at"], name: "index_reading_samples_on_series"
    t.index ["book_id"], name: "index_reading_samples_on_book_id"
    t.index ["device_id"], name: "index_reading_samples_on_device_id"
    t.index ["sampled_at"], name: "index_reading_samples_on_sampled_at"
    t.index ["user_id"], name: "index_reading_samples_on_user_id"
  end

  create_table "reading_states", force: :cascade do |t|
    t.integer "annotation_count", default: 0, null: false
    t.integer "book_id", null: false
    t.datetime "content_mtime", null: false
    t.datetime "created_at", null: false
    t.integer "device_id", null: false
    t.integer "last_position"
    t.datetime "parsed_at"
    t.string "path", null: false
    t.float "progress_percent"
    t.string "progress_source"
    t.string "sha256", null: false
    t.text "sidecar_files"
    t.integer "size", null: false
    t.datetime "updated_at", null: false
    t.integer "user_id"
    t.string "kindle_sha256"
    t.index ["book_id", "device_id", "user_id"], name: "index_reading_states_on_book_id_and_device_id_and_user_id", unique: true
    t.index ["book_id", "device_id"], name: "index_reading_states_on_book_id_and_device_id_for_nobody", unique: true, where: "user_id IS NULL"
    t.index ["book_id"], name: "index_reading_states_on_book_id"
    t.index ["content_mtime"], name: "index_reading_states_on_content_mtime"
    t.index ["device_id"], name: "index_reading_states_on_device_id"
    t.index ["user_id"], name: "index_reading_states_on_user_id"
  end

  create_table "sessions", force: :cascade do |t|
    t.datetime "created_at", null: false
    t.string "ip_address"
    t.datetime "updated_at", null: false
    t.string "user_agent"
    t.integer "user_id", null: false
    t.index ["user_id"], name: "index_sessions_on_user_id"
  end

  create_table "smart_shelves", force: :cascade do |t|
    t.datetime "created_at", null: false
    t.string "name", null: false
    t.integer "position", null: false
    t.text "rules", default: "{}", null: false
    t.datetime "updated_at", null: false
    t.index ["name"], name: "index_smart_shelves_on_name", unique: true
    t.index ["position"], name: "index_smart_shelves_on_position"
  end

  create_table "users", force: :cascade do |t|
    t.boolean "admin", default: false, null: false
    t.datetime "created_at", null: false
    t.string "email_address", null: false
    t.string "password_digest", null: false
    t.integer "preferred_device_id"
    t.text "reader_preferences", default: "{}", null: false
    t.datetime "updated_at", null: false
    t.string "name", default: "", null: false
    t.boolean "child", default: false, null: false
    t.text "child_categories", default: "[\"fiction/kids_ya\"]", null: false
    t.index ["email_address"], name: "index_users_on_email_address", unique: true
    t.index ["preferred_device_id"], name: "index_users_on_preferred_device_id"
  end

  create_table "vocab_entries", force: :cascade do |t|
    t.integer "book_id"
    t.text "context"
    t.datetime "created_at", null: false
    t.text "gloss"
    t.string "lang", null: false
    t.string "lemma", null: false
    t.datetime "updated_at", null: false
    t.integer "user_id", null: false
    t.string "word", null: false
    t.datetime "looked_up_at"
    t.index ["book_id", "updated_at"], name: "index_vocab_entries_on_book_id_and_updated_at"
    t.index ["book_id"], name: "index_vocab_entries_on_book_id"
    t.index ["user_id", "book_id", "lemma", "lang"], name: "index_vocab_entries_on_dedupe_key", unique: true
    t.index ["user_id", "updated_at"], name: "index_vocab_entries_on_user_id_and_updated_at"
    t.index ["user_id"], name: "index_vocab_entries_on_user_id"
  end

  create_table "web_articles", force: :cascade do |t|
    t.integer "user_id", null: false
    t.integer "book_id"
    t.integer "device_id"
    t.text "url", null: false
    t.text "final_url"
    t.string "title"
    t.string "site"
    t.string "status", default: "pending", null: false
    t.text "error"
    t.datetime "finished_at"
    t.datetime "created_at", null: false
    t.datetime "updated_at", null: false
    t.index ["book_id"], name: "index_web_articles_on_book_id"
    t.index ["device_id"], name: "index_web_articles_on_device_id"
    t.index ["user_id", "created_at"], name: "index_web_articles_on_user_id_and_created_at"
    t.index ["user_id"], name: "index_web_articles_on_user_id"
  end

  add_foreign_key "annotations", "books"
  add_foreign_key "annotations", "devices"
  add_foreign_key "annotations", "users", on_delete: :nullify
  add_foreign_key "book_files", "books"
  add_foreign_key "child_books", "books"
  add_foreign_key "child_books", "users"
  add_foreign_key "conversions", "book_files"
  add_foreign_key "conversions", "books"
  add_foreign_key "deliveries", "books"
  add_foreign_key "deliveries", "devices"
  add_foreign_key "deliveries", "users", on_delete: :nullify
  add_foreign_key "device_syncs", "devices"
  add_foreign_key "devices", "users", column: "main_user_id", on_delete: :nullify
  add_foreign_key "import_files", "book_files", on_delete: :nullify
  add_foreign_key "import_tokens", "users"
  add_foreign_key "kindle_lookups", "books", on_delete: :nullify
  add_foreign_key "kindle_lookups", "devices", on_delete: :cascade
  add_foreign_key "kindle_lookups", "users", on_delete: :nullify
  add_foreign_key "kosync_credentials", "users"
  add_foreign_key "kosync_progresses", "kosync_credentials"
  add_foreign_key "reader_positions", "books"
  add_foreign_key "reader_positions", "users"
  add_foreign_key "reading_samples", "books"
  add_foreign_key "reading_samples", "devices"
  add_foreign_key "reading_samples", "users"
  add_foreign_key "reading_states", "books"
  add_foreign_key "reading_states", "devices"
  add_foreign_key "reading_states", "users", on_delete: :nullify
  add_foreign_key "sessions", "users"
  add_foreign_key "users", "devices", column: "preferred_device_id", on_delete: :nullify
  add_foreign_key "vocab_entries", "books"
  add_foreign_key "vocab_entries", "users"
  add_foreign_key "web_articles", "books", on_delete: :nullify
  add_foreign_key "web_articles", "devices", on_delete: :nullify
  add_foreign_key "web_articles", "users", on_delete: :cascade
end
