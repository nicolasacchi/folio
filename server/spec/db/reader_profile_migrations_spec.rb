require "rails_helper"
require Rails.root.join("db/migrate/20261221110000_add_name_to_users")
require Rails.root.join("db/migrate/20261221110100_add_user_to_deliveries")
require Rails.root.join("db/migrate/20261221110200_add_reader_profiles_to_devices")

# The three reader-profile migrations, run the way the migrator runs them (in
# a transaction, foreign keys on) against a small database of its own. On
# SQLite a migration that rebuilds a table DROPs it, which fires every
# ON DELETE SET NULL pointing at it: none of these may empty
# devices.main_user_id, users.preferred_device_id or deliveries.user_id.
RSpec.describe "Reader profile migrations" do
  let(:db) { ActiveRecord::ConnectionAdapters::SQLite3Adapter.new(adapter: "sqlite3", database: ":memory:") }

  before do
    db.create_table(:users) do |t|
      t.string :email_address, null: false
      t.integer :preferred_device_id
    end
    db.create_table(:devices) do |t|
      t.string :name, null: false
      t.integer :main_user_id
      t.foreign_key :users, column: :main_user_id, on_delete: :nullify
    end
    db.add_foreign_key :users, :devices, column: :preferred_device_id, on_delete: :nullify
    db.create_table(:books) { |t| t.string :title }
    db.create_table(:deliveries) do |t|
      t.references :book, null: false, foreign_key: true
      t.references :device, null: false, foreign_key: true
    end
    db.execute("INSERT INTO users (id, email_address) VALUES (1, 'nik@example.com'), (2, 'serena.rossi@example.com')")
    db.execute("INSERT INTO devices (id, name, main_user_id) VALUES (1, 'kindle-pw12', 1)")
    db.execute("UPDATE users SET preferred_device_id = 1")
    db.execute("INSERT INTO books (id, title) VALUES (1, 'Stoner')")
    db.execute("INSERT INTO deliveries (id, book_id, device_id) VALUES (1, 1, 1)")
  end

  after { db.disconnect! }

  def migrate(migration, direction)
    ActiveRecord::Migration.suppress_messages do
      db.transaction { migration.new.exec_migration(db, direction) }
    end
  end

  def links
    { main_user: db.select_value("SELECT main_user_id FROM devices WHERE id = 1"),
      preferred: db.select_values("SELECT preferred_device_id FROM users ORDER BY id") }
  end

  def owner = db.select_value("SELECT user_id FROM deliveries WHERE id = 1")

  it "enforces foreign keys, like the app's own connection" do
    expect(db.select_value("PRAGMA foreign_keys")).to eq(1)
    db.execute("DELETE FROM users WHERE id = 2")
    db.execute("INSERT INTO users (id, email_address) VALUES (2, 'serena.rossi@example.com')")

    expect(db.select_values("SELECT preferred_device_id FROM users ORDER BY id")).to eq([ 1, nil ])
  end

  it "names every user after the email, and keeps the device's main user and the users' preferred Kindle" do
    migrate(AddNameToUsers, :up)

    expect(db.select_values("SELECT name FROM users ORDER BY id")).to eq([ "Nik", "Serena.rossi" ])
    expect(links).to eq(main_user: 1, preferred: [ 1, 1 ])
    expect { db.execute("INSERT INTO users (email_address, name) VALUES ('x@example.com', NULL)") }
      .to raise_error(ActiveRecord::NotNullViolation)
  end

  it "keeps every link through all three, up and down again" do
    [ AddNameToUsers, AddUserToDeliveries, AddReaderProfilesToDevices ].each { |migration| migrate(migration, :up) }

    expect(links).to eq(main_user: 1, preferred: [ 1, 1 ])
    expect(owner).to be_nil
    expect(db.select_value("SELECT reader_profiles FROM devices WHERE id = 1")).to eq(1)

    [ AddReaderProfilesToDevices, AddUserToDeliveries, AddNameToUsers ].each { |migration| migrate(migration, :down) }

    expect(links).to eq(main_user: 1, preferred: [ 1, 1 ])
    expect(db.columns(:users).map(&:name)).not_to include("name")
    expect(db.columns(:devices).map(&:name)).not_to include("reader_profiles")
    expect(db.columns(:deliveries).map(&:name)).not_to include("user_id")
  end

  it "keeps a delivery's owner when the users and devices columns go and come back" do
    [ AddNameToUsers, AddUserToDeliveries, AddReaderProfilesToDevices ].each { |migration| migrate(migration, :up) }
    db.execute("UPDATE deliveries SET user_id = 2 WHERE id = 1")

    [ [ AddNameToUsers, :down ], [ AddNameToUsers, :up ],
      [ AddReaderProfilesToDevices, :down ], [ AddReaderProfilesToDevices, :up ] ].each do |migration, direction|
      migrate(migration, direction)

      expect(owner).to eq(2), "#{migration} #{direction}"
      expect(links).to eq(main_user: 1, preferred: [ 1, 1 ]), "#{migration} #{direction}"
    end
  end
end
