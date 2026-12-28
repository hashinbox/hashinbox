// The logs and their stream, as the log view (`@/_components/logs`) reads them: every
// organization's and the server's own (`/api/logs`) on a server of one, when the user may, else the
// organization's (`/api/org/logs`).
import {
  allLogsList,
  allLogsListOperation,
  allLogsStream,
  allLogTargetsList,
  logMessagesList,
  logsList,
  logsStream,
  logTargetsList,
} from '@hashinbox/client';
import { api } from '@/api/client';
import { settings } from '@/settings';
import { may } from '@/store/session';

/** A filter as query text: `level`, `target`, `network`, `job_id`, `before`, `after`… */
type Query = Record<string, string>;

/** Whether to read above the organization. */
const readsAll = () => !settings.multitenant && may(allLogsListOperation);

/** One server-sent event: its name and its JSON data. */
interface StreamEvent {
  event: string;
  data: unknown;
}

/** The message templates, read once a session (again after a failed read). */
let messages: Promise<Record<string, string>> | undefined;

export const logSource = {
  read: (query: Query, cursor: string | undefined) =>
    (readsAll() ? allLogsList : logsList)(api, {
      ...query,
      ...(cursor !== undefined && { cursor }),
    }),
  /**
   * Hands `onEvent` each entry of the stream, window after window (the
   * handle resumes after the last id: none missed, none twice); `signal`
   * stops it.
   */
  listen: async (query: Query, onEvent: (event: StreamEvent) => void, signal: AbortSignal) => {
    const stream = (readsAll() ? allLogsStream : logsStream)(api, query);
    signal.addEventListener('abort', () => stream.stop(), { once: true });
    if (signal.aborted) stream.stop();
    for await (const { event, data } of stream)
      onEvent({ event, data: JSON.parse(data) as unknown });
  },
  targets: () =>
    (readsAll() ? allLogTargetsList : logTargetsList)(api).then((list) => list.targets),
  messages: () =>
    (messages ??= logMessagesList(api).then(
      (list) => list.messages,
      (error: unknown) => {
        messages = undefined;
        throw error;
      },
    )),
};
