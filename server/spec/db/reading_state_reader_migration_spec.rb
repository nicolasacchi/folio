require "rails_helper"
require Rails.root.join("db/migrate/20261222100000_add_user_to_reading_states")

# AddUserToReadingStates, run the way the migrator runs it (in a transaction,
# foreign keys on) against a small database of its own: every state goes to
# the owner of the book on its device when there is one, its bundle file is
# renamed with it, and the way down leaves one state per book and device
# again. Like the reader-profile migrations it must not empty a link to
# `users` or `devices` (it rebuilds neither).
RSpec.describe "Reading state reader migration" do
  let(:db) { ActiveRecord::ConnectionAdapters::SQLite3Adapter.new(adapter: "sqlite3", database: ":memory:") }
  # The book directories under the reading-state root, one per book id.
  let(:directories) { { 1 => "mig-#{SecureRandom.hex(6)}", 2 => "mig-#{SecureRandom.hex(6)}" } }

  before do
    db.create_table(:users) do |t|
      t.string :email_address, null: false
      t.integer :preferred_device_id
    end
    db.create_table(:devices) do |t|
      t.string :name, null: false
      t.string :kind, null: false, default: "kindle"
      t.integer :main_user_id
      t.foreign_key :users, column: :main_user_id, on_delete: :nullify
    end
    db.add_foreign_key :users, :devices, column: :preferred_device_id, on_delete: :nullify
    db.create_table(:books) { |t| t.string :title }
    db.create_table(:deliveries) do |t|
      t.references :book, null: false, foreign_key: true
      t.references :device, null: false, foreign_key: true
      t.references :user, null: true, foreign_key: { on_delete: :nullify }
      t.datetime :removed_at
    end
    db.create_table(:reading_states) do |t|
      t.references :book, null: false, foreign_key: true
      t.references :device, null: false, foreign_key: true
      t.string :path, null: false
      t.datetime :content_mtime, null: false
      t.integer :size, null: false
      t.string :sha256, null: false
      t.float :progress_percent
      t.timestamps
    end
    db.add_index :reading_states, [ :book_id, :device_id ], unique: true

    db.execute("INSERT INTO users (id, email_address) VALUES (1, 'nicola@example.com'), (2, 'serena@example.com')")
    db.execute("INSERT INTO devices (id, name, kind, main_user_id) VALUES (1, 'kindle-old', 'kindle', 1), " \
               "(3, 'kindle-pw12', 'kindle', NULL), (9, 'Folio Web', 'web', NULL)")
    db.execute("UPDATE users SET preferred_device_id = 3")
    db.execute("INSERT INTO books (id, title) VALUES (1, 'Stoner'), (2, 'Solaris')")
  end

  after do
    directories.each_value { |name| FileUtils.rm_rf(Library.reading_states_root.join(name)) }
    db.disconnect!
  end

  def migrate(direction)
    ActiveRecord::Migration.suppress_messages do
      db.transaction { AddUserToReadingStates.new.exec_migration(db, direction) }
    end
  end

  def deliver(book, device, owner: nil, removed: false)
    db.execute("INSERT INTO deliveries (book_id, device_id, user_id, removed_at) VALUES (#{book}, #{device}, " \
               "#{owner || "NULL"}, #{removed ? "'2026-12-01 10:00:00'" : "NULL"})")
  end

  # A state row with its bundle on disk; returns the row id.
  def state(book, device, bytes:, user: nil, at: "2026-12-20 10:00:00", name: nil)
    name ||= user ? "device-#{device}-user-#{user}.tar.gz" : "device-#{device}.tar.gz"
    path = "#{directories.fetch(book)}/#{name}"
    FileUtils.mkdir_p(Library.reading_states_root.join(path).dirname)
    File.binwrite(Library.reading_states_root.join(path), bytes)
    columns = "book_id, device_id, path, content_mtime, size, sha256, progress_percent, created_at, updated_at"
    values = "#{book}, #{device}, '#{path}', '#{at}', #{bytes.bytesize}, 'sha-#{bytes}', 42.5, '#{at}', '#{at}'"
    if db.column_exists?(:reading_states, :user_id)
      columns += ", user_id"
      values += ", #{user || "NULL"}"
    end
    db.execute("INSERT INTO reading_states (#{columns}) VALUES (#{values})")
    db.select_value("SELECT last_insert_rowid()")
  end

  # [user_id, file name, the bytes its path points at] of a state.
  def row(id)
    user_id, path = db.select_rows("SELECT user_id, path FROM reading_states WHERE id = #{id}").first
    file = Library.reading_states_root.join(path)
    [ user_id, File.basename(path), file.file? ? File.binread(file) : nil ]
  end

  def files(book) = Library.reading_states_root.join(directories.fetch(book)).children.map { |file| file.basename.to_s }

  def links
    { main_user: db.select_value("SELECT main_user_id FROM devices WHERE id = 1"),
      preferred: db.select_values("SELECT preferred_device_id FROM users ORDER BY id"),
      owners: db.select_values("SELECT user_id FROM deliveries ORDER BY id") }
  end

  describe "up" do
    it "gives a state to the owner of the book on that device, and renames its bundle after them" do
      deliver(1, 3, owner: 1)
      id = state(1, 3, bytes: "nicola-on-pw12")

      migrate(:up)

      expect(row(id)).to eq([ 1, "device-3-user-1.tar.gz", "nicola-on-pw12" ])
      expect(files(1)).to eq([ "device-3-user-1.tar.gz" ])
    end

    it "leaves the state of a shared book, and of a book never delivered there, nobody's under its old name" do
      deliver(1, 1)
      shared = state(1, 1, bytes: "shared")
      undelivered = state(2, 1, bytes: "undelivered")

      migrate(:up)

      expect(row(shared)).to eq([ nil, "device-1.tar.gz", "shared" ])
      expect(row(undelivered)).to eq([ nil, "device-1.tar.gz", "undelivered" ])
    end

    it "follows the owner of the delivery on the state's own device, removed or not" do
      deliver(1, 1, owner: 2, removed: true)
      deliver(1, 3, owner: 1)
      old = state(1, 1, bytes: "on-the-old-kindle")
      new = state(1, 3, bytes: "on-the-pw12")

      migrate(:up)

      expect(row(old)).to eq([ 2, "device-1-user-2.tar.gz", "on-the-old-kindle" ])
      expect(row(new)).to eq([ 1, "device-3-user-1.tar.gz", "on-the-pw12" ])
    end

    it "leaves the web device's write-back states nobody's" do
      deliver(1, 3, owner: 1)
      written_back = state(1, 9, bytes: "rewritten-by-the-server")

      migrate(:up)

      expect(row(written_back)).to eq([ nil, "device-9.tar.gz", "rewritten-by-the-server" ])
    end

    it "points an owned state at its new name even when its bundle is missing" do
      deliver(1, 3, owner: 1)
      id = state(1, 3, bytes: "lost")
      FileUtils.rm_f(Library.reading_states_root.join(directories[1], "device-3.tar.gz"))

      migrate(:up)

      expect(row(id)).to eq([ 1, "device-3-user-1.tar.gz", nil ])
    end

    it "keeps every other column of every state" do
      deliver(1, 3, owner: 1)
      state(1, 3, bytes: "kept")
      state(2, 3, bytes: "also-kept", at: "2026-11-02 08:30:00")

      migrate(:up)

      expect(db.select_rows("SELECT book_id, device_id, size, sha256, progress_percent FROM reading_states ORDER BY id"))
        .to eq([ [ 1, 3, 4, "sha-kept", 42.5 ], [ 2, 3, 9, "sha-also-kept", 42.5 ] ])
      expect(db.select_values("SELECT content_mtime FROM reading_states ORDER BY id").map { |at| at.to_s.first(19) })
        .to eq([ "2026-12-20 10:00:00", "2026-11-02 08:30:00" ])
    end

    it "then allows one state per reader beside nobody's, and no second of either" do
      deliver(1, 3, owner: 1)
      state(1, 3, bytes: "his")
      migrate(:up)

      state(1, 3, bytes: "hers", user: 2)
      state(1, 3, bytes: "nobodys")

      expect { state(1, 3, bytes: "his-again", user: 1, name: "x.tar.gz") }.to raise_error(ActiveRecord::RecordNotUnique)
      expect { state(1, 3, bytes: "nobodys-again", name: "y.tar.gz") }.to raise_error(ActiveRecord::RecordNotUnique)
    end

    it "makes a deleted user's states nobody's, and keeps the links to users and devices" do
      deliver(1, 3, owner: 2)
      id = state(1, 3, bytes: "hers")
      db.execute("UPDATE devices SET main_user_id = 1 WHERE id = 3")

      migrate(:up)
      expect(links).to eq(main_user: 1, preferred: [ 3, 3 ], owners: [ 2 ])

      db.execute("DELETE FROM users WHERE id = 2")
      expect(row(id).first).to be_nil
    end
  end

  describe "down" do
    before do
      deliver(1, 3, owner: 1)
      migrate(:up)
    end

    it "puts a reader's only state back under the old name, bundle included" do
      id = state(1, 3, bytes: "his", user: 1)

      migrate(:down)

      expect(db.column_exists?(:reading_states, :user_id)).to be(false)
      expect(db.select_rows("SELECT path FROM reading_states WHERE id = #{id}"))
        .to eq([ [ "#{directories[1]}/device-3.tar.gz" ] ])
      expect(File.binread(Library.reading_states_root.join(directories[1], "device-3.tar.gz"))).to eq("his")
      expect(files(1)).to eq([ "device-3.tar.gz" ])
    end

    it "keeps the newest state of a book on a device and drops the others with their bundles" do
      state(1, 3, bytes: "nobodys", at: "2026-12-18 10:00:00")
      state(1, 3, bytes: "his", user: 1, at: "2026-12-19 10:00:00")
      newest = state(1, 3, bytes: "hers", user: 2, at: "2026-12-21 10:00:00")
      elsewhere = state(1, 1, bytes: "old-kindle", at: "2026-12-01 10:00:00")

      migrate(:down)

      expect(db.select_values("SELECT id FROM reading_states ORDER BY id")).to eq([ newest, elsewhere ].sort)
      expect(File.binread(Library.reading_states_root.join(directories[1], "device-3.tar.gz"))).to eq("hers")
      expect(File.binread(Library.reading_states_root.join(directories[1], "device-1.tar.gz"))).to eq("old-kindle")
      expect(files(1)).to contain_exactly("device-3.tar.gz", "device-1.tar.gz")
    end

    it "keeps nobody's state where it is when it is the newest" do
      state(1, 3, bytes: "his", user: 1, at: "2026-12-19 10:00:00")
      newest = state(1, 3, bytes: "nobodys", at: "2026-12-21 10:00:00")

      migrate(:down)

      expect(db.select_values("SELECT id FROM reading_states")).to eq([ newest ])
      expect(File.binread(Library.reading_states_root.join(directories[1], "device-3.tar.gz"))).to eq("nobodys")
      expect(files(1)).to eq([ "device-3.tar.gz" ])
    end

    it "allows one state per book and device again, and goes up again from there" do
      state(1, 3, bytes: "his", user: 1)
      migrate(:down)

      expect { state(1, 3, bytes: "second", name: "z.tar.gz") }.to raise_error(ActiveRecord::RecordNotUnique)

      migrate(:up)
      expect(db.select_rows("SELECT user_id, path FROM reading_states"))
        .to eq([ [ 1, "#{directories[1]}/device-3-user-1.tar.gz" ] ])
      expect(links).to eq(main_user: 1, preferred: [ 3, 3 ], owners: [ 1 ])
    end
  end
end
