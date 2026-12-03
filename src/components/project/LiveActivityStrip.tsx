import { memo, useEffect, useState } from "react";
import { describeLiveRun, formatElapsed, type LiveRunActivity } from "../../lib/liveActivity";
import { shirtColor } from "../../office/layout";
import type { Agent } from "../../types";

interface Props {
  activities: LiveRunActivity[];
  agents: Agent[];
}

/** 实时执行动态卡：展示正在运行成员的阶段、脱敏当前动作、最近微轨迹与秒表耗时；结束后自动收起。 */
export const LiveActivityStrip = memo(function LiveActivityStrip({ activities, agents }: Props) {
  const [now, setNow] = useState(() => Date.now());
  const activeCount = activities.length;

  useEffect(() => {
    if (activeCount === 0) return;
    setNow(Date.now());
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [activeCount]);

  if (activeCount === 0) return null;

  const nameOf = (agentId: string) => agents.find((agent) => agent.id === agentId)?.name ?? "成员";

  return (
    <section className="studio-live-activity-list" aria-label="实时执行动态" aria-live="polite">
      {activities.map((activity) => {
        const view = describeLiveRun(activity);
        const name = nameOf(activity.agentId);
        return (
          <div key={activity.runId} className="studio-live-activity-card">
            <div className="studio-live-activity-head">
              <span
                className="studio-live-activity-dot"
                aria-hidden="true"
                style={{ backgroundColor: shirtColor(activity.agentId) }}
              />
              <span className="studio-live-activity-name">{name}</span>
              <span className="studio-live-activity-stage">{activity.stage}</span>
              <span className="studio-live-activity-elapsed" title="本回合已耗时">
                {formatElapsed(activity.startedAt, now)}
              </span>
            </div>
            <p className="studio-live-activity-current">{view.headline}</p>
            {view.trail.length > 0 && (
              <ul className="studio-live-activity-trail">
                {view.trail.map((item) => (
                  <li key={`${activity.runId}-${item.seq}`}>{item.text}</li>
                ))}
              </ul>
            )}
          </div>
        );
      })}
    </section>
  );
});
