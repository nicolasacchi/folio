require "rails_helper"
require Rails.root.join("db/migrate/20261223100000_add_child_profiles")
require Rails.root.join("db/migrate/20261223100100_create_child_books")

# The two migrations of the children's profile, run the way the migrator runs
# them (in a transaction, foreign keys on) against a small database of its own.
# Neither may rebuild `users` or `devices`: on SQLite that DROPs the table and
# empties every ON DELETE SET NULL column that points at it.
RSpec.describe "Child profile migrations" do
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
    db.execute("INSERT INTO users (id, email_address) VALUES (1, 'nik@example.com'), (2, 'egon@example.com')")
    db.execute("INSERT INTO devices (id, name, main_user_id) VALUES (1, 'kindle-pw12', 1)")
    db.execute("UPDATE users SET preferred_device_id = 1")
    db.execute("INSERT INTO books (id, title) VALUES (1, 'Harbour Lights')")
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

  it "makes nobody a child and asks for no code, and keeps every link, up and down again" do
    [ AddChildProfiles, CreateChildBooks ].each { |migration| migrate(migration, :up) }

    expect(db.select_rows("SELECT child, child_categories FROM users")).to eq([ [ 0, '["fiction/kids_ya"]' ] ] * 2)
    expect(db.select_value("SELECT leave_code FROM devices")).to be_nil
    expect(links).to eq(main_user: 1, preferred: [ 1, 1 ])

    [ CreateChildBooks, AddChildProfiles ].each { |migration| migrate(migration, :down) }

    expect(links).to eq(main_user: 1, preferred: [ 1, 1 ])
    expect(db.columns(:users).map(&:name)).to contain_exactly("id", "email_address", "preferred_device_id")
    expect(db.columns(:devices).map(&:name)).to contain_exactly("id", "name", "main_user_id")
    expect(db.table_exists?(:child_books)).to be(false)
  end

  it "holds one word per child and book, and refuses to lose it with the user" do
    [ AddChildProfiles, CreateChildBooks ].each { |migration| migrate(migration, :up) }
    insert = "INSERT INTO child_books (user_id, book_id, allowed, created_at, updated_at) VALUES (2, 1, 0, '2026-12-23', '2026-12-23')"
    db.execute(insert)

    expect { db.execute(insert) }.to raise_error(ActiveRecord::RecordNotUnique)
    expect { db.execute("DELETE FROM users WHERE id = 2") }.to raise_error(ActiveRecord::InvalidForeignKey)
  end
end
