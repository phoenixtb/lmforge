import { expect, it } from 'vitest';
import { describeMismatch, versionMismatch } from './version';

it('ignores patch releases and what is no version', () => {
  expect(versionMismatch('0.3.1', '0.3.1')).toBeNull();
  expect(versionMismatch('0.3.1', '0.3.9')).toBeNull();
  expect(versionMismatch('v0.3.1', '0.3.2-rc.1')).toBeNull();
  expect(versionMismatch('dev', '0.3.1')).toBeNull();
  expect(versionMismatch('0.3.1', '')).toBeNull();
});

it('says which side is older', () => {
  expect(versionMismatch('0.3.1', '0.4.0')).toBe('app_older');
  expect(versionMismatch('0.10.0', '0.9.5')).toBe('engine_older');
  expect(versionMismatch('0.9.0', '1.0.0')).toBe('app_older');
});

it('follows the engine about the oldest app that works', () => {
  expect(versionMismatch('0.3.1', '0.3.2', '0.3.2')).toBe('app_too_old');
  expect(versionMismatch('0.3.2', '0.4.0', '0.3.2')).toBe('app_older');
  expect(versionMismatch('0.3.2', '0.3.2', '?')).toBeNull();
});

it('names both versions, the machine, and what to update', () => {
  const versions = { app: '0.3.1', engine: '0.5.0', minApp: '0.4.0' };
  expect(describeMismatch('app_too_old', versions, 'gpu box')).toMatch(/0\.3\.1.*gpu box.*0\.4\.0.*Update the app/);
  expect(describeMismatch('app_older', versions, 'gpu box')).toMatch(/0\.3\.1.*gpu box.*0\.5\.0.*Update the app/);
  expect(describeMismatch('engine_older', versions, 'gpu box')).toMatch(/gpu box.*0\.5\.0.*0\.3\.1.*Update the engine/);
});
