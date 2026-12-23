# A reader's display name: what the web header, the device pages and the
# Kindle's People screen call a person. The email stays the sign-in name.
# Existing users start with the email's local part, capitalised (at most 24
# characters, the length the Kindle draws), and are renamed on the Users page.
#
# This must never rebuild `users`. On SQLite a rebuild copies the table, DROPs
# it and creates it again, and a migration runs in a transaction, where
# `PRAGMA foreign_keys = OFF` is ignored: the DROP would fire every
# `ON DELETE SET NULL` that points at users (devices.main_user_id, and
# deliveries.user_id from the next migration on) and silently empty them.
# Hence a plain ADD COLUMN with a default (NOT NULL without one, and
# change_column_null, both rebuild) and a raw DROP COLUMN on the way down
# (remove_column rebuilds too). The model fills the name and refuses a blank.
class AddNameToUsers < ActiveRecord::Migration[8.1]
  def up
    add_column :users, :name, :string, null: false, default: ""
    select_rows("SELECT id, email_address FROM users").each do |id, email|
      name = email.to_s.split("@").first.to_s.gsub(/[[:cntrl:]]/, "").strip.capitalize.first(24).presence || "Reader"
      execute("UPDATE users SET name = #{quote(name)} WHERE id = #{Integer(id)}")
    end
  end

  def down
    execute "ALTER TABLE users DROP COLUMN name"
  end
end
