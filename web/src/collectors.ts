import { useEffect, useState } from "react";
import { type CollectorStatus, type DeveloperStatus, fetchCollectorStatus, isUnsupported } from "./api";
import { formatRelativeAge } from "./format";
import type { LiveFeed } from "./shared";

export function describeCollector(dev: DeveloperStatus, serverTime: string) {
  const now = Date.parse(serverTime);
  const age = (date: string | null) => date ? `${formatRelativeAge(date, now)} ago` : null;
  const upload = age(dev.last_upload_at);
  const seen = age(dev.last_seen_at);
  const last = upload ? `last upload ${upload}` : "no uploads yet";
  const recording = dev.state === "recording";
  const never = dev.state === "never";
  const label = recording ? "Recording" : never ? "Not uploading yet" : "Not uploading";
  const title = recording
    ? `Your collector is active (${seen ? `last seen ${seen} · ` : ""}${last}).`
    : never
      ? `No collector has uploaded for @${dev.actor_handle} yet. Run tapekeep setup or tapekeep up.`
      : "Your collector is not running. Run tapekeep up (or tapekeep watch for a team) to resume recording.";
  return {
    state: dev.state,
    label: !recording && !never && upload ? `${label} · ${upload}` : label,
    title,
    facet: `@${dev.actor_handle} · ${label} · ${last}`,
  };
}

function describeCollectors(status: CollectorStatus) {
  const developers = new Map<string, ReturnType<typeof describeCollector>>();
  let self;
  for (const dev of status.developers) {
    const info = describeCollector(dev, status.server_time);
    developers.set(dev.actor_handle, info);
    if (dev.is_self) self = info;
  }
  return { self, developers };
}

export function useCollectors(handle: string | undefined, live: LiveFeed) {
  const [status, setStatus] = useState<ReturnType<typeof describeCollectors> | null>(null);
  useEffect(() => {
    setStatus(null);
    if (!handle) return;
    const controller = new AbortController();
    let timer = 0;
    let pending = false;
    const refresh = async () => {
      if (pending || controller.signal.aborted) return;
      pending = true;
      try {
        const next = await fetchCollectorStatus(controller.signal);
        if (!controller.signal.aborted) setStatus(describeCollectors(next));
      } catch (err) {
        if (controller.signal.aborted) return;
        setStatus(null);
        if (isUnsupported(err)) stop();
      } finally {
        pending = false;
      }
    };
    const off = live.subscribe((event) => {
      if (event.type !== "trace_ingested" || timer) return;
      timer = window.setTimeout(() => {
        timer = 0;
        void refresh();
      }, 1000);
    });
    const poll = window.setInterval(refresh, 30_000);
    function stop() {
      controller.abort();
      off();
      window.clearTimeout(timer);
      window.clearInterval(poll);
    }
    void refresh();
    return stop;
  }, [handle, live]);
  return status;
}
