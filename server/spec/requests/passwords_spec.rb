require "rails_helper"

RSpec.describe "Password reset", type: :request do
  let!(:marco) { create(:user, email_address: "marco@example.com", name: "Marco") }
  let!(:nicola) { create(:user, email_address: "nik@example.com", name: "Nicola") }

  def reset(password: "a-new-password", confirmation: password)
    put password_path(marco.password_reset_token), params: { password: password, password_confirmation: confirmation }
  end

  it "sets the new password" do
    reset

    expect(response).to redirect_to(new_session_path)
    expect(marco.reload.authenticate("a-new-password")).to be_truthy
  end

  # Whoever signed in with the old password may be reading as somebody else
  # by now (PATCH /session), so the reset ends every session, not only the
  # ones that still carry this user's id.
  it "ends every session, including one that signed in as this user and switched reader" do
    post session_path, params: { email_address: marco.email_address, password: "password" }
    patch session_path(user_id: nicola.id)
    switched = Session.sole
    expect(switched.user).to eq(nicola)
    nicola.sessions.create!(ip_address: "2.2.2.2", user_agent: "laptop")

    reset

    expect(Session.count).to eq(0)
    get root_path
    expect(response).to redirect_to(new_session_path)
  end

  it "ends no session when the passwords do not match" do
    session = nicola.sessions.create!(ip_address: "2.2.2.2", user_agent: "laptop")

    reset(confirmation: "something-else")

    expect(Session.where(id: session.id)).to exist
    expect(marco.reload.authenticate("password")).to be_truthy
  end
end
