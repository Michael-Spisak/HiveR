import { clock, toWindows } from './windows';

describe('schedule windows', () => {
  it('keeps a window inside one day', () => {
    expect(toWindows(0, '08:30', '17:00')).toEqual([{ weekday: 0, start_min: 510, end_min: 1020 }]);
  });

  it('reads an end of 00:00 as midnight', () => {
    expect(toWindows(2, '22:00', '00:00')).toEqual([
      { weekday: 2, start_min: 1320, end_min: 1440 },
    ]);
    expect(clock(1440)).toBe('00:00');
  });

  it('splits a window past midnight and wraps Sunday to Monday', () => {
    expect(toWindows(6, '22:00', '06:00')).toEqual([
      { weekday: 6, start_min: 1320, end_min: 1440 },
      { weekday: 0, start_min: 0, end_min: 360 },
    ]);
  });

  it('drops an empty window', () => {
    expect(toWindows(1, '09:00', '09:00')).toEqual([]);
  });
});
