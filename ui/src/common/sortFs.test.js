import { afterEach, beforeEach, describe, expect, it } from 'vitest'

import { DEFAULT_LOCALE, i18n, LOCALES } from './i18n'
import { sortLabel } from './sortFs'

const FIELDS = ['name', 'size', 'mtime', 'type']

describe('sortLabel', () => {
	beforeEach(() => {
		i18n.setLocale(DEFAULT_LOCALE)
	})

	afterEach(() => {
		i18n.setLocale(DEFAULT_LOCALE)
		localStorage.clear()
	})

	// The GUI e2e helpers find the button by this exact English text.
	it('keeps the English wording', () => {
		expect(FIELDS.map((field) => sortLabel(field, 'asc'))).toEqual([
			'Sort: Name ↑',
			'Sort: Size ↑',
			'Sort: Date modified ↑',
			'Sort: File type ↑',
		])
		expect(sortLabel('name', 'desc')).toBe('Sort: Name ↓')
	})

	it('falls back to the name for an unknown field', () => {
		expect(sortLabel('nope', 'asc')).toBe('Sort: Name ↑')
	})

	it('follows the interface language', () => {
		i18n.setLocale('ru')
		expect(sortLabel('name', 'asc')).toBe('Сортировка: Имя ↑')
		expect(sortLabel('size', 'desc')).toBe('Сортировка: Размер ↓')
	})

	it.each(LOCALES.filter((l) => l.code !== DEFAULT_LOCALE).map((l) => l.code))(
		'leaves no English in %s',
		(code) => {
			i18n.setLocale(code)
			for (const field of FIELDS) {
				expect(sortLabel(field, 'asc')).not.toMatch(/Sort|Name|Size|Date|File/)
			}
		},
	)
})
