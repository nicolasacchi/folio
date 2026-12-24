class SessionsController < ApplicationController
  allow_unauthenticated_access only: %i[ new create ]
  rate_limit to: 10, within: 3.minutes, only: :create, with: -> { redirect_to new_session_path, alert: "Try again later." }

  def new
  end

  def create
    if user = User.authenticate_grown_up(params.permit(:email_address, :password))
      start_new_session_for user
      redirect_to after_authentication_url
    else
      redirect_to new_session_path, alert: "Try another email address or password."
    end
  end

  # Reader profiles: whoever is signed in becomes another reader in one tap,
  # with no password between them (the people of one Folio share its books
  # and its Kindles; the sign-in page is what keeps strangers out). The
  # session row itself changes user, so the cookie and its age stay as they
  # are, and the reader lands back on the page they were on. A session
  # therefore says nothing about who signed in: removing a user or changing a
  # password ends all of them (UsersController, PasswordsController). A child
  # cannot sign in for the same reason, but a grown-up may read as one here, and
  # then still sees the whole library.
  def update
    reader = User.find(params[:user_id])
    Current.session.update!(user: reader)
    redirect_back fallback_location: root_path, notice: "Reading as #{reader.name}.", status: :see_other
  end

  def destroy
    terminate_session
    redirect_to new_session_path, status: :see_other
  end
end
