import { useState } from "react";
import type { FormEvent } from "react";

import { api, errorMessage } from "../../api/client";
import { useClientContext } from "../../app/context";
import { useUnsavedChanges } from "../../app/UnsavedChanges";
import { Button, Field, Notice } from "../../components/ui";

export function CredentialsForm({ forced = false }: { forced?: boolean }) {
  const { context, refresh } = useClientContext();
  const [username, setUsername] = useState(context?.account?.username ?? "");
  const [current, setCurrent] = useState("");
  const [password, setPassword] = useState("");
  const [confirmation, setConfirmation] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [saved, setSaved] = useState(false);
  const [submitted, setSubmitted] = useState(false);
  const [baseline, setBaseline] = useState(username);
  const markSaved = useUnsavedChanges(
    username !== baseline || !!current || !!password || !!confirmation,
    JSON.stringify([username, current, password, confirmation]),
  );
  const fields = {
    username: username.trim() ? undefined : "Enter your username.",
    current: current ? undefined : "Enter your current password.",
    password:
      password.length < 12
        ? "Use at least 12 characters."
        : password === current
          ? "Choose a password different from your current one."
          : undefined,
    confirmation: !confirmation
      ? "Confirm your new password."
      : password !== confirmation
        ? "The new passwords do not match."
        : undefined,
  };
  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    setSubmitted(true);
    setError("");
    setSaved(false);
    const invalid = Object.entries(fields).find(([, message]) => message);
    if (invalid) {
      const field = event.currentTarget.elements.namedItem(invalid[0]);
      if (field instanceof HTMLInputElement) field.focus();
      return;
    }
    setBusy(true);
    try {
      await api("/account/credentials", "put", {
        body: {
          current_password: current,
          new_password: password,
          new_username: username.trim(),
        },
      });
      markSaved();
      setSubmitted(false);
      setBaseline(username);
      setCurrent("");
      setPassword("");
      setConfirmation("");
      setSaved(true);
      await refresh();
    } catch (error) {
      setError(errorMessage(error));
    } finally {
      setBusy(false);
    }
  }
  return (
    <form className="form-stack credentials-form" noValidate onSubmit={submit}>
      <Field
        disabled={busy}
        label="Username"
        name="username"
        required
        autoComplete="username"
        value={username}
        error={submitted ? fields.username : undefined}
        onChange={(event) => setUsername(event.target.value)}
      />
      <Field
        disabled={busy}
        label="Current password"
        name="current"
        type="password"
        autoComplete="current-password"
        required
        value={current}
        error={submitted ? fields.current : undefined}
        onChange={(event) => setCurrent(event.target.value)}
      />
      <Field
        disabled={busy}
        label="New password"
        name="password"
        type="password"
        autoComplete="new-password"
        minLength={12}
        required
        value={password}
        error={submitted ? fields.password : undefined}
        onChange={(event) => setPassword(event.target.value)}
        hint="Use at least 12 characters. Choose a password you do not use elsewhere."
      />
      <Field
        disabled={busy}
        label="Confirm new password"
        name="confirmation"
        type="password"
        autoComplete="new-password"
        minLength={12}
        required
        value={confirmation}
        error={submitted ? fields.confirmation : undefined}
        onChange={(event) => setConfirmation(event.target.value)}
      />
      {error && <Notice kind="error">{error}</Notice>}
      {saved && (
        <Notice kind="success">Your credentials have been updated.</Notice>
      )}
      <Button type="submit" variant="primary" disabled={busy}>
        {busy ? "Updating…" : forced ? "Save profile" : "Update credentials"}
      </Button>
    </form>
  );
}
