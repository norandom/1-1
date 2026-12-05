import { CircleHelp } from 'lucide-react';
import { Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from '@/components/ui/tooltip';
import { GRAPHICS_GUIDE, GRAPHICS_GUIDE_NOTE, GRAPHICS_OPTIONS } from '../../lib/host-experience';

/** Three dots, filled up to `score`, read out as "2 of 3". */
function Score({ score }: { score: 1 | 2 | 3 }) {
  return <span role="img" aria-label={`${score} of 3`} className="tracking-widest">{'●'.repeat(score)}{'○'.repeat(3 - score)}</span>;
}

const label = (value: string) => GRAPHICS_OPTIONS.find(([key]) => key === value)?.[1].replace(' (default)', '') ?? value;

/** What each Graphics value is good for, behind a (?) next to the select. */
export function GraphicsGuide() {
  // Its own provider, so the form also renders outside the app shell (tests).
  return <TooltipProvider><Tooltip>
    <TooltipTrigger asChild>
      <button type="button" aria-label="What each codec is good for" className="text-muted-foreground hover:text-foreground">
        <CircleHelp size={14} />
      </button>
    </TooltipTrigger>
    <TooltipContent side="right" className="max-w-md p-3">
      <table className="text-left text-xs">
        <thead>
          <tr><th className="pr-3 font-medium">Codec</th><th className="pr-3 font-medium">Text</th><th className="pr-3 font-medium">Motion</th><th className="pr-3 font-medium">Low bandwidth</th></tr>
        </thead>
        <tbody>
          {GRAPHICS_GUIDE.map((row) => <tr key={row.value} className="align-top">
            <td className="pr-3 pt-1.5">
              <div className="font-medium">{label(row.value)}</div>
              <div className="opacity-80">{row.goodFor}</div>
            </td>
            <td className="pr-3 pt-1.5"><Score score={row.text} /></td>
            <td className="pr-3 pt-1.5"><Score score={row.motion} /></td>
            <td className="pr-3 pt-1.5"><Score score={row.bandwidth} /></td>
          </tr>)}
        </tbody>
      </table>
      <p className="mt-2 text-xs opacity-80">{GRAPHICS_GUIDE_NOTE}</p>
    </TooltipContent>
  </Tooltip></TooltipProvider>;
}
